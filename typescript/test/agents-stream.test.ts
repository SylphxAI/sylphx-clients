import { expect, test } from 'bun:test'
import { Sylphx, streamAgentSession } from '../src/index.js'

const name = 'orgs/o/projects/p/envs/e/agent_sessions/s'
const headers = { 'content-type': 'text/event-stream' }
const encode = (value: string) => new TextEncoder().encode(value)

function sse(...chunks: string[]) {
	return new Response(
		new ReadableStream({
			start(controller) {
				for (const chunk of chunks) controller.enqueue(encode(chunk))
				controller.close()
			},
		}),
		{ headers },
	)
}

test('parses three named frames across chunk boundaries and resumes using only durable ids', async () => {
	const sequence = '9007199254740993'
	const cursors: (string | null)[] = []
	const client = new Sylphx({
		fetch: async (url, init) => {
			expect(url.pathname).toBe(`/v1/${name}:stream`)
			expect(url.searchParams.get('after')).toBe('3')
			expect(url.searchParams.get('include_deltas')).toBe('false')
			cursors.push(new Headers(init.headers).get('last-event-id'))
			return cursors.length === 1
				? sse(
						':keepalive\r\n\r\nevent: session_event\r',
						`\nid: ${sequence}\r\ndata: {"type":"status",\r\n`,
						'data: "turn":"1","status_change":{"state":"running"}}\r\n\r\n',
						'event: token_delta\ndata: {"kind":"text_delta","delta":"hi","turn":1,"index":0,"timestamp_ms":10,"ephemeral":true}\n\n',
						'event: delta_lagged\ndata: {"skipped":2,"reason":"subscriber_lagged","ephemeral":true}\n\n',
						'event: session_event\nid: 123\ndata: {"incomplete":true}\n',
					)
				: sse(
						'event: session_event\nid: 9007199254740994\ndata: {"type":"status","turn":"1","status_change":{"state":"idle"}}\n\n',
					)
		},
	})
	const frames = await Array.fromAsync(
		streamAgentSession(client, name, { after: '3', includeDeltas: false, stopOnTerminalTurn: '1' }),
	)
	expect(cursors).toEqual([null, sequence])
	expect(frames).toEqual([
		{
			event: 'session_event',
			id: sequence,
			data: { type: 'status', turn: '1', statusChange: { state: 'running' } },
		},
		{
			event: 'token_delta',
			data: {
				kind: 'text_delta',
				delta: 'hi',
				turn: 1,
				index: 0,
				timestamp_ms: 10,
				ephemeral: true,
			},
		},
		{ event: 'delta_lagged', data: { skipped: 2, reason: 'subscriber_lagged', ephemeral: true } },
		{
			event: 'session_event',
			id: '9007199254740994',
			data: { type: 'status', turn: '1', statusChange: { state: 'idle' } },
		},
	])
})

test('abort cancels a pending read and does not reconnect', async () => {
	const controller = new AbortController()
	let signal: AbortSignal | null | undefined
	let cancels = 0
	const body = new ReadableStream<Uint8Array>({
		start(stream) {
			stream.enqueue(encode('event: session_event\nid: 1\ndata: {}\n\n'))
		},
		cancel() {
			cancels++
		},
	})
	let fetches = 0
	const stream = streamAgentSession(
		{
			fetch: async (_, init) => {
				fetches++
				signal = init.signal
				return new Response(body, { headers })
			},
		},
		name,
		{ signal: controller.signal },
	)
	expect((await stream.next()).done).toBe(false)
	const pending = stream.next()
	controller.abort()
	expect((await pending).done).toBe(true)
	expect(signal?.aborted).toBe(true)
	expect(cancels).toBe(1)
	expect(body.locked).toBe(false)
	expect(fetches).toBe(1)
})

test('does not retry an authentication denial or an invalid response', async () => {
	for (const status of [403, 200]) {
		let fetches = 0
		const stream = streamAgentSession(
			{
				fetch: async () => {
					fetches++
					return new Response('{}', { status })
				},
			},
			name,
		)
		await expect(stream.next()).rejects.toThrow()
		expect(fetches).toBe(1)
	}
})
