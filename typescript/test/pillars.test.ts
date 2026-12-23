import { describe, expect, test } from 'bun:test'
import {
	computeDeterministicStepId,
	computeWorkflowReplayHash,
	createSylphx,
	type SqlExecutor,
	Sylphx,
	WorkflowFatalError,
} from '../src/index.js'

function mockFetch(
	handler: (url: URL, init: RequestInit, body: unknown) => Response | Promise<Response>,
) {
	const calls: { method: string; path: string; body: unknown; headers: Headers }[] = []
	const fetch = async (input: URL, init: RequestInit = {}) => {
		const url = input instanceof URL ? input : new URL(String(input))
		const rawBody = typeof init.body === 'string' ? init.body : undefined
		const parsed = rawBody ? JSON.parse(rawBody) : undefined
		const headers = new Headers(init.headers)
		calls.push({ method: init.method ?? 'GET', path: url.pathname, body: parsed, headers })
		return handler(url, init, parsed)
	}
	return { fetch, calls }
}

describe('Clean-cut 8-pillar @sylphx/sdk facade', () => {
	const env = 'orgs/org_1/projects/proj_1/envs/prod'

	test('createSylphx wires all 8 product pillars matching contracts/products.toml', () => {
		const client = createSylphx({
			apiKey: 'sylphx_sk_test',
			baseUrl: 'https://api.test',
			env,
		})
		for (const pillar of [
			'compute',
			'data',
			'security',
			'flow',
			'comms',
			'observe',
			'ai',
			'money',
		] as const) {
			expect(client[pillar]).toBeDefined()
		}

		// Legacy Sylphx preserves existing DataApi/AiApi/MoneyApi while exposing non-colliding pillars
		const legacy = new Sylphx({ apiKey: 'sylphx_sk_test', baseUrl: 'https://api.test', env })
		expect(legacy.compute).toBeDefined()
		expect(legacy.security).toBeDefined()
		expect(legacy.flow).toBeDefined()
		expect(legacy.comms).toBeDefined()
		expect(legacy.observe).toBeDefined()
		expect(legacy.pillars.data).toBeDefined()
		expect(legacy.data.objects).toBeDefined()
	})

	test('data pillar: typed HTTP SQL query + transaction rollback + Upstash KV + storage + search', async () => {
		const sqlLog: string[] = []
		const executor: SqlExecutor = {
			async query(sql, params) {
				sqlLog.push(sql)
				if (sql.startsWith('SELECT')) {
					return {
						rows: [{ id: params?.[0] ?? 1, email: 'ada@acme.dev' }] as never,
						rowCount: 1,
					}
				}
				return { rows: [], rowCount: 1 }
			},
		}

		const mock = mockFetch((url, init, body) => {
			const b = body as Record<string, unknown> | undefined
			if (url.pathname.startsWith('/v1/kv/ns_1/')) {
				if (init.method === 'PUT') {
					return Response.json({ key: 'session:1', version: '1' })
				}
				return Response.json({
					value: {
						key: 'session:1',
						value: btoa(JSON.stringify({ userId: 'usr_1', plan: 'pro' })),
						version: '1',
					},
				})
			}
			if (url.pathname === '/v1/kv-increments') {
				return Response.json({ value: { value: btoa('42') } })
			}
			if (url.pathname.startsWith('/v1/objects/bkt_1/')) {
				if (init.method === 'PUT') {
					return Response.json({ object: { bucketId: 'bkt_1', key: 'hello.txt', sizeBytes: '5' } })
				}
				return Response.json({
					object: { bucketId: 'bkt_1', key: 'hello.txt' },
					body: btoa('world'),
				})
			}
			if (
				url.pathname.startsWith('/v1/documents/idx_1/') ||
				url.pathname.startsWith('/v1/search/idx_1/documents/')
			) {
				return Response.json({ document: { documentId: 'doc_1' } })
			}
			if (url.pathname === '/v1/search/idx_1') {
				expect(b?.query).toBe('durable workflows')
				return Response.json({
					hits: [{ document: { documentId: 'doc_1' }, score: 0.99 }],
					totalHits: '1',
				})
			}
			return Response.json({ error: `unmatched:${init.method}:${url.pathname}` }, { status: 404 })
		})

		const sx = createSylphx({
			apiKey: 'sylphx_sk_test',
			baseUrl: 'https://api.test',
			env,
			sqlExecutor: executor,
			kvNamespaceId: 'ns_1',
			bucketId: 'bkt_1',
			searchIndexId: 'idx_1',
			fetch: mock.fetch,
		})

		const users = await sx.data.sql.query<{ id: number; email: string }>(
			'SELECT id, email FROM users WHERE id = $1',
			[7],
		)
		expect(users.rows[0]?.email).toBe('ada@acme.dev')

		await sx.data.sql.transaction(async (tx) => {
			await tx.query('INSERT INTO audit VALUES ($1)', ['ok'])
		})
		expect(sqlLog).toEqual([
			'SELECT id, email FROM users WHERE id = $1',
			'BEGIN',
			'INSERT INTO audit VALUES ($1)',
			'COMMIT',
		])

		sqlLog.length = 0
		await expect(
			sx.data.sql.transaction(async (tx) => {
				await tx.query('INSERT INTO audit VALUES ($1)', ['fail'])
				throw new Error('constraint_violation')
			}),
		).rejects.toThrow('constraint_violation')
		expect(sqlLog).toEqual(['BEGIN', 'INSERT INTO audit VALUES ($1)', 'ROLLBACK'])

		await sx.data.kv.set('session:1', { userId: 'usr_1', plan: 'pro' }, { ex: 3600, nx: true })
		const val = await sx.data.kv.get<{ userId: string; plan: string }>('session:1')
		expect(val).toEqual({ userId: 'usr_1', plan: 'pro' })
		expect(await sx.data.kv.incr('visits')).toBe(42)

		await sx.data.storage.put('hello.txt', 'world', { contentType: 'text/plain' })
		const obj = await sx.data.storage.get('hello.txt')
		expect(obj?.text()).toBe('world')

		await sx.data.search.upsert('doc_1', { title: 'Durable Workflows' }, { vector: [0.1, 0.2] })
		const hits = await sx.data.search.query({ query: 'durable workflows', limit: 5 })
		expect(hits.hits?.[0]?.document?.documentId).toBe('doc_1')
	})

	test('comms pillar: Resend-grade emails.send + RFC 5322 display name + emails.batch', async () => {
		const mock = mockFetch((url, _init, body) => {
			if (url.pathname.endsWith('/messages')) {
				const b = body as { recipient?: string; content?: Record<string, unknown> }
				return Response.json({
					uid: `msg_${b.recipient}`,
					name: `${env}/messages/msg_${b.recipient}`,
					state: 'queued',
				})
			}
			return Response.json({}, { status: 404 })
		})

		const sx = createSylphx({
			apiKey: 'sylphx_sk_test',
			baseUrl: 'https://api.test',
			env,
			fetch: mock.fetch,
		})

		const single = await sx.comms.emails.send({
			from: 'Acme Cloud <no-reply@acme.dev>',
			to: 'user@example.com',
			subject: 'Welcome',
			html: '<p>Hello</p>',
			replyTo: 'support@acme.dev',
		})
		expect(single.id).toBe('msg_user@example.com')
		const firstReq = mock.calls[0]?.body as {
			recipient: string
			content: { sender_address: string; sender_name: string; subject: string; html_body: string }
			reply_to: string
		}
		expect(firstReq.content.sender_address).toBe('no-reply@acme.dev')
		expect(firstReq.content.sender_name).toBe('Acme Cloud')
		expect(firstReq.reply_to).toBe('support@acme.dev')

		const batch = await sx.comms.emails.batch([
			{ from: 'a@acme.dev', to: 'one@example.com', subject: 'One', text: '1' },
			{ from: 'a@acme.dev', to: [], subject: 'Empty', text: 'fail' },
			{ from: 'a@acme.dev', to: 'two@example.com', subject: 'Two', html: '<b>2</b>' },
		])
		expect(batch.sentCount).toBe(2)
		expect(batch.failedCount).toBe(1)
		expect(batch.results[1]?.ok).toBe(false)
	})

	test('flow pillar: Code-First defineWorkflow step.run/sleep/waitForEvent/waitForHuman + deterministic hashing + webhooks.verify', async () => {
		const sx = createSylphx({
			apiKey: 'sylphx_sk_test',
			baseUrl: 'https://api.test',
			env,
		})

		const executed: string[] = []
		const hireWorkflow = sx.flow.defineWorkflow<{ applicantId: string }>(
			'hire-screening',
			async (ctx, step) => {
				const score = await step.run('score', async () => {
					executed.push(`score:${ctx.input.applicantId}`)
					return { score: 0.91 }
				})
				await step.sleep('cool-off', '1h')
				const ev = await step.waitForEvent<{ verified: boolean }>('bg-check', 'background.done', {
					timeout: 60_000,
				})
				const approval = await step.waitForHuman<{ note: string }>('manager-review', {
					title: 'Approve hire?',
					timeout: '7d',
				})
				if (!approval.approved) {
					throw new WorkflowFatalError('rejected', 'Manager declined candidate')
				}
				return {
					applicantId: ctx.input.applicantId,
					score: score.score,
					bgVerified: ev.payload?.verified ?? false,
					approvedBy: approval.actor,
				}
			},
		)

		const baseRun = {
			name: `${env}/workflows/hire-screening/runs/run_1`,
			uid: 'run_01JXYZ',
			workflow: 'hire-screening',
			generation: 1,
			scheduleTime: null,
		}

		// Turn 1: runs `score`, then suspends at `cool-off` sleep
		const turn1 = await hireWorkflow.execute({
			schema: 'sylphx.workflows.invocation.v1',
			run: baseRun,
			input: { applicantId: 'app_9' },
			steps: {},
			seq: 1,
		})
		expect(turn1).toEqual({
			schema: 'sylphx.workflows.step.v1',
			ops: [
				{ op: 'step', id: 'score', output: { score: 0.91 } },
				{ op: 'sleep', id: 'cool-off', for: '3600s' },
			],
		})
		expect(executed).toEqual(['score:app_9'])

		// Turn 2: replays `score` & `cool-off` without re-running fn, then suspends on `waitForEvent`
		const turn2 = await hireWorkflow.execute({
			schema: 'sylphx.workflows.invocation.v1',
			run: baseRun,
			input: { applicantId: 'app_9' },
			steps: {
				score: { status: 'done', output: { score: 0.91 } },
				'cool-off': { status: 'done' },
			},
			seq: 2,
		})
		expect(turn2.ops).toEqual([
			{ op: 'wait', id: 'bg-check', signal: 'background.done', timeout: '60s' },
		])
		expect(executed).toEqual(['score:app_9'])

		// Turn 3: waits on human approval (`human.manager-review`)
		const turn3 = await hireWorkflow.execute({
			schema: 'sylphx.workflows.invocation.v1',
			run: baseRun,
			input: { applicantId: 'app_9' },
			steps: {
				score: { status: 'done', output: { score: 0.91 } },
				'cool-off': { status: 'done' },
				'bg-check': { status: 'done', output: { verified: true } },
			},
			seq: 3,
		})
		expect(turn3.ops).toEqual([
			{ op: 'wait', id: 'manager-review', signal: 'human.manager-review', timeout: '604800s' },
		])

		// Turn 4: human approves -> completes workflow
		const turn4Req = new Request('https://app.example.com/api/workflows', {
			method: 'POST',
			headers: { 'content-type': 'application/json', 'Sylphx-Attempt': '1' },
			body: JSON.stringify({
				schema: 'sylphx.workflows.invocation.v1',
				run: baseRun,
				input: { applicantId: 'app_9' },
				steps: {
					score: { status: 'done', output: { score: 0.91 } },
					'cool-off': { status: 'done' },
					'bg-check': { status: 'done', output: { verified: true } },
					'manager-review': { status: 'done', output: { approved: true, actor: 'usr_mgr' } },
				},
				seq: 4,
			}),
		})
		const turn4Res = await hireWorkflow.handler()(turn4Req)
		expect(turn4Res.status).toBe(200)
		expect(await turn4Res.json()).toEqual({
			schema: 'sylphx.workflows.step.v1',
			ops: [
				{
					op: 'complete',
					output: {
						applicantId: 'app_9',
						score: 0.91,
						bgVerified: true,
						approvedBy: 'usr_mgr',
					},
				},
			],
		})

		// Deterministic step id & replay hash checks
		expect(computeDeterministicStepId('wf', 'Charge Card', 0)).toBe('charge-card')
		expect(computeDeterministicStepId('wf', 'Charge Card', 1)).toBe(
			computeDeterministicStepId('wf', 'Charge Card', 1),
		)
		expect(computeDeterministicStepId('wf', 'Charge Card', 1)).not.toBe(
			computeDeterministicStepId('wf', 'Charge Card', 2),
		)
		const h1 = computeWorkflowReplayHash('wf', { a: { status: 'done', output: 1 } })
		const h2 = computeWorkflowReplayHash('wf', { a: { status: 'done', output: 1 } })
		expect(h1).toBe(h2)

		// Standard Webhooks verification helper
		const webhookKey = `whsec_${Buffer.from('test-webhook-signing-key').toString('base64')}`
		const ts = Math.floor(Date.now() / 1000)
		const payload = JSON.stringify({ event: 'user.created' })
		const sig = await sx.flow.webhooks.sign('msg_1', ts, payload, webhookKey)
		await sx.flow.webhooks.verify(
			payload,
			new Headers({
				'webhook-id': 'msg_1',
				'webhook-timestamp': String(ts),
				'webhook-signature': sig,
			}),
			webhookKey,
		)
	})

	test('observe, compute, security, ai, and money pillars dispatch cleanly', async () => {
		const mock = mockFetch((url) => {
			if (url.pathname.endsWith('error_groups:capture')) {
				return Response.json({ sampleRate: 1, errorEvent: { uid: 'err_1' } })
			}
			if (url.pathname.endsWith('analytics_events:batch')) {
				return Response.json({ acceptedCount: 1, duplicateCount: 0, rejectedCount: 0 })
			}
			if (url.pathname === '/v1/chat/completions') {
				return Response.json({ id: 'chatcmpl_1', choices: [{ message: { content: 'hi' } }] })
			}
			if (url.pathname.endsWith('releases:deploy')) {
				return Response.json({ name: `${env}/releases/rel_1`, done: true })
			}
			if (url.pathname === '/v1/whoami') {
				return Response.json({ org: 'org_1', project: 'proj_1', env: 'prod' })
			}
			if (url.pathname.endsWith(':check')) {
				return Response.json({ entitled: true, limit: '1000' })
			}
			return Response.json({})
		})

		const sx = createSylphx({
			apiKey: 'sylphx_sk_test',
			baseUrl: 'https://api.test',
			env,
			serviceName: 'checkout-api',
			release: 'v1.2.3',
			fetch: mock.fetch,
		})

		sx.observe.addBreadcrumb({ category: 'http', message: 'POST /checkout' })
		const errRes = await sx.observe.captureException(new TypeError('Invalid coupon'), {
			tags: { route: '/checkout' },
		})
		expect(errRes.sampleRate).toBe(1)

		const provider = sx.observe.flags.createOpenFeatureProvider({ mode: 'remote' })
		expect(provider.metadata.name).toBe('sylphx')

		const trackRes = await sx.observe.analytics.track({
			event: 'checkout.started',
			userId: 'usr_1',
			properties: { plan: 'pro' },
		})
		expect(trackRes.acceptedCount).toBe(1)

		const chat = await sx.ai.chat({
			model: 'claude-sonnet-4-5',
			messages: [{ role: 'user', content: 'ping' }],
		})
		expect((chat as { id: string }).id).toBe('chatcmpl_1')

		const who = await sx.security.whoami()
		expect(who.org).toBe('org_1')

		const entitled = await sx.money.entitlements.check({
			subject: { endUser: 'usr_1' },
			feature: 'seats',
		})
		expect(entitled.entitled).toBe(true)

		await sx.compute.deploy({ commit: 'a'.repeat(40) })
		expect(mock.calls.some((c) => c.path.endsWith('releases:deploy'))).toBe(true)
	})
})

test('AI requests use the configured platform prefix, including POST streams', async () => {
	const mock = mockFetch((url, init, body) => {
		expect(url.origin).toBe('https://platform.test')
		expect(url.pathname.startsWith('/tenant/v1/')).toBe(true)
		expect(init.method).toBe('POST')
		if (!(body as { stream?: boolean }).stream) return Response.json({ id: 'ok' })
		expect(new Headers(init.headers).get('accept')).toBe('text/event-stream')
		expect(new Headers(init.headers).get('content-type')).toBe('application/json')
		return new Response('data: {"id":"first"}\n\ndata: [DONE]\n\n', {
			headers: { 'content-type': 'text/event-stream' },
		})
	})
	const sx = createSylphx({
		baseUrl: 'https://platform.test/tenant/',
		apiKey: 'sylphx_sk_test',
		fetch: mock.fetch,
	})
	const input = { model: 'test/model', messages: [{ role: 'user', content: 'hello' }] }
	await sx.ai.chat(input)
	await sx.ai.embeddings({ model: input.model, input: 'hello' })
	const chunks = []
	for await (const chunk of sx.ai.chat({ ...input, stream: true })) chunks.push(chunk)
	expect(chunks).toEqual([{ id: 'first' }])
	expect(mock.calls).toHaveLength(3)
})
