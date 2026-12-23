import { expect, test } from 'bun:test'
import { runAgentSession } from '../src/agents-run.js'
import { type FetchLike, Sylphx } from '../src/index.js'

const env = 'orgs/org_a/projects/prj_a/envs/env_a'
const agent = `${env}/agents/example`
const source = `${env}/agent_sessions/source`
const target = `${env}/agent_sessions/target`
const sent = { type: 'user_message', sequence: '41', turn: '3' }
const status = { type: 'status', sequence: '42', turn: '3', status_change: { state: 'running' } }
const finished = {
	type: 'response',
	sequence: '43',
	turn: '3',
	response: { text: 'Final answer', usage: { input_tokens: '9' } },
}

function event(data: { sequence: string }) {
	return (
		'id: ' +
		data.sequence +
		'\r\nevent: session_event\r\ndata: ' +
		JSON.stringify(data) +
		'\r\n\r\n'
	)
}

function sse(...chunks: string[]) {
	return new Response(
		new ReadableStream({
			start(controller) {
				for (const chunk of chunks) controller.enqueue(new TextEncoder().encode(chunk))
				controller.close()
			},
		}),
		{ headers: { 'content-type': 'text/event-stream' } },
	)
}

function mock(...requests: FetchLike[]) {
	let index = 0
	const client = new Sylphx({
		baseUrl: 'https://example.test',
		apiVersion: 'test-version',
		apiKey: ['test', 'key'].join('-'),
		maxRetries: 0,
		fetch: (url, init) => {
			expect(url.origin).toBe('https://example.test')
			expect(new Headers(init.headers).get('sylphx-version')).toBe('test-version')
			expect(new Headers(init.headers).get('authorization')).toBe('Bearer test-key')
			const request = requests[index++]
			if (!request) throw new Error(`Unexpected request: ${init.method} ${url}`)
			return request(url, init)
		},
	})
	return { client, done: () => expect(index).toBe(requests.length) }
}

function capture(session: string, turn = '3'): FetchLike[] {
	return ['runtime', 'execution'].map((purpose) => async (url, init) => {
		expect(url.pathname).toBe('/v1/' + env + '/agents:capture-credential')
		const body = JSON.parse(String(init.body))
		expect(body.purpose).toBe(purpose)
		expect(body.session).toBe(session)
		expect(body.turn).toBe(turn)
		expect(body.allowed_tools).toEqual([purpose === 'runtime' ? 'runtime_api' : 'inference'])
		return Response.json({ handle: purpose + '-handle' })
	})
}

function send(session: string, turn = '3'): FetchLike {
	return async (url, init) => {
		expect(init.method).toBe('POST')
		expect(url.pathname).toBe(`/v1/${session}:send`)
		expect(JSON.parse(String(init.body))).toEqual({
			message: { parts: [{ text: 'Prompt' }] },
			execution: {
				turn,
				runtime_credential_handle: 'runtime-handle',
				credentials: { inference: { handle: 'execution-handle' } },
			},
		})
		return Response.json(sent)
	}
}

function watch(session: string, after: string, response: Response): FetchLike {
	return async (url, init) => {
		expect(init.method).toBe('GET')
		expect(url.pathname).toBe(`/v1/${session}/session_events`)
		const headers = new Headers(init.headers)
		expect(headers.get('accept')).toBe('text/event-stream')
		expect(headers.get('last-event-id')).toBe(after)
		return response
	}
}

test('creates an agent and session, sends the prompt, and decodes the turn response', async () => {
	const { client, done } = mock(
		async (url, init) => {
			expect(init.method).toBe('POST')
			expect(url.pathname).toBe(`/v1/${env}/agents`)
			expect(JSON.parse(String(init.body))).toEqual({
				spec: {
					instructions: 'Be brief',
					models: { primary: 'test/model#high', light: 'test/model#high' },
				},
			})
			return Response.json({ name: agent })
		},
		async (url, init) => {
			expect(init.method).toBe('POST')
			expect(url.pathname).toBe(`/v1/${env}/agent_sessions`)
			expect(JSON.parse(String(init.body))).toEqual({ agent })
			return Response.json({ name: target, agent, turn_count: '2' })
		},
		...capture(target),
		send(target),
		watch(target, '41', sse(event(status).slice(0, 7), event(status).slice(7), event(finished))),
	)
	const result = await runAgentSession({
		client,
		env,
		model: 'test/model',
		effort: 'high',
		instructions: 'Be brief',
		prompt: 'Prompt',
	})
	expect(result).toEqual({
		session: { name: target, agent, turnCount: '2' },
		turnEvent: sent,
		text: 'Final answer',
		usage: { inputTokens: '9' },
		events: [
			sent,
			{ type: 'status', sequence: '42', turn: '3', statusChange: { state: 'running' } },
			{ ...finished, response: { text: 'Final answer', usage: { inputTokens: '9' } } },
		],
	})
	done()
})

test('reuses a session and follows the durable log in JSON mode', async () => {
	const { client, done } = mock(
		async (url, init) => {
			expect(init.method).toBe('GET')
			expect(url.pathname).toBe(`/v1/${source}`)
			return Response.json({ name: source, agent, turn_count: '2' })
		},
		...capture(source),
		send(source),
		...['41', '42'].map(
			(after): FetchLike =>
				async (url, init) => {
					expect(url.pathname).toBe(`/v1/${source}/session_events`)
					expect(url.searchParams.get('filter')).toBe(`sequence > ${after}`)
					expect(url.searchParams.get('wait')).toBe('30s')
					expect(new Headers(init.headers).get('accept')).toBe('application/json')
					return Response.json({ session_events: [after === '41' ? status : finished] })
				},
		),
	)
	const result = await runAgentSession({
		client,
		env,
		session: source,
		prompt: 'Prompt',
		stream: false,
	})
	expect(result.session.name).toBe(source)
	expect(result.text).toBe('Final answer')
	done()
})

for (const throughEventSequence of [undefined, '9007199254740993']) {
	test(
		'forks at ' +
			(throughEventSequence ?? 'the default boundary') +
			' and resumes SSE after disconnect',
		async () => {
			const deltas: string[] = []
			const observed: (string | undefined)[] = []
			const { client, done } = mock(
				async (url, init) => {
					expect(init.method).toBe('POST')
					expect(url.pathname).toBe(`/v1/${source}:fork`)
					expect(new Headers(init.headers).get('idempotency-key')).toBeTruthy()
					expect(JSON.parse(String(init.body))).toEqual(
						throughEventSequence === undefined
							? {}
							: { through_event_sequence: throughEventSequence },
					)
					return Response.json({ name: target, agent, last_event_sequence: '40', turn_count: '2' })
				},
				...capture(target),
				send(target),
				watch(
					target,
					'41',
					sse(
						': keepalive\r\n\r\n',
						event(status),
						'event: token_delta\ndata: {"kind":"text_delta","turn":3,"index":99,"delta":"Partial"}\n\n',
						'event: token_delta\ndata: {"kind":"text_delta","turn":2,"delta":"Old"}\n\n',
						'event: delta_lagged\ndata: {"skipped":1}\n\n',
					),
				),
				watch(target, '42', sse(event(status), event(finished))),
			)
			const result = await runAgentSession({
				client,
				env,
				prompt: 'Prompt',
				forkFrom: { session: source, throughEventSequence },
				onDelta: (delta) => deltas.push(delta),
				onEvent: (entry) => observed.push(entry.sequence),
			})
			expect(result.session).toEqual({
				name: target,
				agent,
				lastEventSequence: '40',
				turnCount: '2',
			})
			expect(result.text).toBe('Final answer')
			expect(deltas).toEqual(['Partial'])
			expect(observed).toEqual(['41', '42', '43'])
			expect(result.events.map((entry) => entry.sequence)).toEqual(observed)
			done()
		},
	)
}

test('creates a session for a supplied agent and cancels an open SSE read on abort', async () => {
	const abort = new AbortController()
	let open!: () => void
	const opened = new Promise<void>((resolve) => {
		open = resolve
	})
	let cancelled = false
	const body = new ReadableStream({
		cancel() {
			cancelled = true
		},
	})
	const { client, done } = mock(
		async (url, init) => {
			expect(init.method).toBe('POST')
			expect(url.pathname.endsWith('/agent_sessions')).toBe(true)
			expect(JSON.parse(String(init.body))).toEqual({ agent })
			return Response.json({ name: target, agent, turn_count: '2' })
		},
		...capture(target),
		send(target),
		async (_url, init) => {
			open()
			expect(init.signal?.aborted).toBe(false)
			return new Response(body, { headers: { 'content-type': 'text/event-stream' } })
		},
	)
	const pending = runAgentSession({ client, env, agent, prompt: 'Prompt', signal: abort.signal })
	await opened
	await Bun.sleep(0)
	const reason = new Error('stop observation')
	abort.abort(reason)
	await expect(pending).rejects.toBe(reason)
	expect(cancelled).toBe(true)
	done()
})

test('effort cannot override a pinned model or duplicate an effort suffix', async () => {
	const { client, done } = mock()
	for (const options of [{ agent }, { model: 'test/model#low' }, { session: source }]) {
		await expect(
			runAgentSession({ client, env, prompt: 'Prompt', effort: 'high', ...options }),
		).rejects.toThrow(TypeError)
	}
	done()
})
