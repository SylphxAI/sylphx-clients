import { expect, test } from 'bun:test'
import { Client, isSylphxError } from '../src/index.js'

const call = { method: 'GET', path: '/events', mutation: false } as const
const headers = { 'content-type': 'text/event-stream; charset=utf-8' }
const encode = (s: string) => new TextEncoder().encode(s)

function response(chunks: Uint8Array[], open = false) {
	return new Response(
		new ReadableStream({
			start(controller) {
				for (const chunk of chunks) controller.enqueue(chunk)
				if (!open) controller.close()
			},
		}),
		{ headers },
	)
}

test('every UTF-8 byte split, split CRLF, and final bare CR yield identical frames', async () => {
	const bytes = encode(
		'\ufeffevent: café\r\n:ping\rid: 7\nid: bad\0id\ndata:  水🙂\r\ndata:a:b\r\n\r\ndata\r\r',
	)
	const check = async (chunks: Uint8Array[]) => {
		const client = new Client({ fetch: async () => response(chunks) })
		expect(await Array.fromAsync(client.streamFrames(call))).toEqual([
			{ event: 'café', id: '7', data: ' 水🙂\na:b' },
			{ event: '', id: undefined, data: '' },
		])
	}
	await check(Array.from(bytes, (_, i) => bytes.subarray(i, i + 1)))
	for (let i = 0; i <= bytes.length; i++) await check([bytes.subarray(0, i), bytes.subarray(i)])
})

test('abort while paused releases the lock and discards buffered events', async () => {
	const controller = new AbortController()
	const res = response([encode('data: 1\r\rdata: 2\r\r')], true)
	const stream = new Client({ fetch: async () => res }).stream<number>(call, controller.signal)
	expect((await stream.next()).value).toBe(1)
	controller.abort()
	expect(res.body?.locked).toBe(false)
	expect((await stream.next()).done).toBe(true)
})

test('pre-abort skips fetch; abort during fetch cancels a late response', async () => {
	const controller = new AbortController()
	let calls = 0
	let reason: unknown
	const client = new Client({
		fetch: async () => {
			calls++
			controller.abort('stop')
			return new Response(
				new ReadableStream({
					cancel: (value) => {
						reason = value
					},
				}),
				{ headers },
			)
		},
	})
	for (let i = 0; i < 2; i++)
		expect(await Array.fromAsync(client.streamFrames(call, controller.signal))).toEqual([])
	expect(calls).toBe(1)
	expect(reason).toBe('stop')
})

test('malformed JSON closes the connection without hiding the parse error', async () => {
	const res = response([encode('data: {\n\n')], true)
	const client = new Client({ fetch: async () => res })
	await expect(client.stream(call).next()).rejects.toBeInstanceOf(SyntaxError)
	expect(res.body?.locked).toBe(false)
})

test('narrow SSE failures by registry code, including non-object HTTP errors', async () => {
	for (const body of ['null', '{"code":"RATE_LIMITED"}']) {
		const client = new Client({ fetch: async () => new Response(body, { status: 429 }) })
		const error: unknown = await client
			.streamFrames(call)
			.next()
			.catch((e: unknown) => e)
		if (!isSylphxError(error, 'RATE_LIMITED')) throw error
		const code: 'RATE_LIMITED' = error.code
		expect(error.status).toBe(429)
		expect(isSylphxError(error)).toBe(true)
		expect(isSylphxError(error, 'INTERNAL')).toBe(false)
		expect(isSylphxError({ code })).toBe(false)
	}
})
