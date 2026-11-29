import { afterEach, expect, jest, test } from 'bun:test'
import { createHash } from 'node:crypto'
import { createSignalBrowser } from '../src/signal.js'

const prefix = 'sylphx.signal.v1.'
const proofKey = `${prefix}anonymous-proof`
const idKey = `${prefix}anonymous`
const apiKey = ['sylphx', 'pk', 'test'].join('_')
const start = Date.UTC(2026, 0, 1)
const afterExpiry = start + 31 * 60_000
const descriptors = Object.getOwnPropertyDescriptors(globalThis)

interface Wire {
	events?: Array<{ distinct_id: string; session_id: string; anonymous_commitment?: string }>
	identify?: { anonymous_id: string; user_id: string; proof: string }
}

function storage(values: Map<string, string>) {
	return {
		getItem: (key: string) => values.get(key) ?? null,
		setItem: (key: string, value: string) => values.set(key, value),
		removeItem: (key: string) => values.delete(key),
	}
}

function fixture(reply: (request: Wire) => Response | Promise<Response> = accepted) {
	jest.spyOn(Date, 'now').mockReturnValue(start)
	const local = new Map([[`${prefix}consent`, 'analytics_only']])
	const session = new Map<string, string>()
	const nav = { globalPrivacyControl: false }
	const win = Object.assign(new EventTarget(), {
		location: { href: 'https://example.com/visit' },
		localStorage: storage(local),
		sessionStorage: storage(session),
	})
	for (const [name, value] of Object.entries({
		window: win,
		navigator: nav,
		document: { cookie: '' },
	})) {
		Object.defineProperty(globalThis, name, { value, configurable: true })
	}
	const sent: Wire[] = []
	const sender = async (_url: string, init?: RequestInit) => {
		const wire = JSON.parse(String(init?.body)) as Wire
		sent.push(wire)
		return reply(wire)
	}
	const open = (linkAnonymousForErasure = true) =>
		createSignalBrowser({
			requireExplicitConsent: true,
			ingest: { apiKey, fetch: sender as unknown as typeof fetch, linkAnonymousForErasure },
		})
	const readMark = () => JSON.parse(win.sessionStorage.getItem(proofKey) ?? 'null')
	return { local, session, nav, win, sent, open, readMark }
}

function accepted() {
	return Response.json({ accepted_events: 1 }, { status: 202 })
}

function digest(proof: string) {
	return createHash('sha256').update(Buffer.from(proof, 'hex')).digest('hex')
}

async function checkout(client: ReturnType<ReturnType<typeof fixture>['open']>) {
	let body: Record<string, unknown> | undefined
	const sender = async (_url: string, init?: RequestInit) => {
		body = JSON.parse(String(init?.body))
		return Response.json({
			binding_id: 'binding',
			checkout_session_id: 'checkout',
			processor_session_id: null,
			expires_at: '2030-01-01T00:00:00Z',
		})
	}
	await client.bindCheckoutAttribution(
		{ checkoutSessionId: 'checkout' },
		{
			apiKey,
			fetch: sender as unknown as typeof fetch,
		},
	)
	return body!
}

const visit = { eventName: 'visit' }

afterEach(() => {
	jest.restoreAllMocks()
	for (const name of ['window', 'navigator', 'document'] as const) {
		const descriptor = descriptors[name]
		if (descriptor) Object.defineProperty(globalThis, name, descriptor)
		else Reflect.deleteProperty(globalThis, name)
	}
})

test('default 31m: checkout never renews; only a successful, fresh beacon ACK enables the new pair', async () => {
	let attempts = 0
	const { sent, local, session, open, readMark } = fixture(() =>
		++attempts === 2 ? new Response(null, { status: 400 }) : accepted(),
	)
	const signal = open()
	const track = () => signal.track(visit)
	expect(await track()).toBe(true)
	const oldMark = readMark()
	const anonymous = local.get(idKey)
	const oldEvent = sent[0]!.events![0]!
	expect(oldEvent.anonymous_commitment).toBe(digest(oldMark.proof))
	jest.spyOn(Date, 'now').mockReturnValue(afterExpiry)
	const oldSlot = session.get(proofKey)
	expect(await checkout(signal)).not.toHaveProperty('signal_anonymous_commitment')
	expect(sent).toHaveLength(1)
	expect(session.get(proofKey)).toBe(oldSlot)
	expect(await track()).toBe(false)
	const newMark = readMark()
	const newEvent = sent[1]!.events![0]!
	expect(newMark.acknowledged).toBe(false)
	expect(newEvent.distinct_id).toBe(oldEvent.distinct_id)
	expect(newEvent.session_id).not.toBe(oldEvent.session_id)
	expect(local.get(idKey)).toBe(anonymous)
	expect(JSON.stringify([...session])).not.toContain(oldMark.proof)
	expect(newEvent.anonymous_commitment).toBe(digest(newMark.proof))
	expect(newEvent.anonymous_commitment).not.toBe(oldEvent.anonymous_commitment)
	expect(await checkout(signal)).not.toHaveProperty('signal_anonymous_commitment')
	expect(sent).toHaveLength(2)
	expect(await track()).toBe(true)
	expect(readMark()).toEqual({ ...newMark, acknowledged: true })
	expect(await checkout(signal)).toMatchObject({
		signal_distinct_id: newEvent.distinct_id,
		signal_session_id: newEvent.session_id,
		signal_anonymous_commitment: newEvent.anonymous_commitment,
	})
	expect(sent).toHaveLength(3)
	signal.identify('member')
	expect(sent[3]?.identify).toEqual({
		user_id: 'member',
		anonymous_id: newEvent.distinct_id,
		proof: newMark.proof,
	})
	// The server checks the exact (anonymous_id, SHA256(proof)), never ID alone.
	expect(digest(sent[3]!.identify!.proof)).not.toBe(oldEvent.anonymous_commitment)
	signal.dispose()
})

test.each([
	'new tab',
	'fresh clone',
	'stale clone',
	'disposal',
	'previously disabled',
] as const)('%s preserves the anonymous ID without reviving a missing proof', async (mode) => {
	const { local, session, win, sent, open, readMark } = fixture()
	const first = open(mode !== 'previously disabled')
	expect(await first.track(visit)).toBe(true)
	const original = local.get(idKey)
	const oldMark = readMark()
	if (mode === 'disposal' || mode === 'previously disabled') first.dispose()
	else if (mode === 'new tab') win.sessionStorage = storage(new Map())
	else win.sessionStorage = storage(new Map(session))
	if (mode === 'stale clone') jest.spyOn(Date, 'now').mockReturnValue(afterExpiry)
	const next = open()
	if (mode !== 'fresh clone')
		expect(await checkout(next)).not.toHaveProperty('signal_anonymous_commitment')
	expect(sent).toHaveLength(1)
	expect(await next.track(visit)).toBe(true)
	const [before, after] = sent.map((r) => r.events![0]!)
	expect(local.get(idKey)).toBe(original)
	expect(after!.distinct_id).toBe(before!.distinct_id)
	expect(after!.anonymous_commitment).toBe(digest(readMark().proof))
	if (mode === 'fresh clone') expect(readMark()).toEqual(oldMark)
	else expect(after!.anonymous_commitment).not.toBe(before!.anonymous_commitment)
	next.dispose()
	first.dispose()
})

// Use the same two-event batch for both provenance paths. Any positive count up
// to its size is sufficient; a transport success alone still returns true.
for (const member of [false, true]) {
	test.each([
		['empty', 202, null, false],
		['malformed', 202, '{', false],
		['enqueue only', 202, '{"enqueued":true}', false],
		['zero', 202, '{"accepted_events":0}', false],
		['negative', 202, '{"accepted_events":-1}', false],
		['fractional', 202, '{"accepted_events":1.5}', false],
		['string', 202, '{"accepted_events":"1"}', false],
		['boolean', 202, '{"accepted_events":true}', false],
		['unsafe', 202, '{"accepted_events":9007199254740992}', false],
		['over batch', 202, '{"accepted_events":3}', false],
		['oversize', 202, '{"accepted_events":1}' + ' '.repeat(1024), false],
		['wrong status', 200, '{"accepted_events":1}', false],
		['positive', 202, '{"accepted_events":1}', true],
		['full batch', 202, '{"accepted_events":2}', true],
	] as const)(
		(member ? 'member' : 'guest') + ' checkout: %s event receipt',
		async (_, status, body, unlocks) => {
			const { open, sent, readMark } = fixture(() => new Response(body, { status }))
			const signal = open()
			try {
				if (member) signal.identify('member')
				expect(await signal.trackBatch([visit, { eventName: 'browse' }])).toBe(true)
				const wire = await checkout(signal)
				const event = sent[0]!.events![0]!
				expect(wire.signal_session_id).toBe(unlocks ? event.session_id : undefined)
				expect(wire.signal_anonymous_commitment).toBe(
					!member && unlocks ? event.anonymous_commitment : undefined,
				)
				if (!member) expect(readMark()?.acknowledged).toBe(unlocks)
				expect(sent).toHaveLength(1)
			} finally {
				signal.dispose()
			}
		},
	)
}

function holdReceiptBody() {
	let begin!: () => void
	let stream!: ReadableStreamDefaultController<Uint8Array>
	const began = new Promise<void>((resolve) => {
		begin = resolve
	})
	const body = new ReadableStream<Uint8Array>(
		{
			start(controller) {
				stream = controller
			},
			pull() {
				begin()
			},
		},
		{ highWaterMark: 0 },
	)
	return {
		began,
		reply: () => new Response(body, { status: 202 }),
		finish() {
			stream.enqueue(new TextEncoder().encode('{"accepted_events":1}'))
			stream.close()
		},
	}
}

for (const member of [false, true]) {
	test.each(['withdrawal', 'GPC', 'reset', 'subject', 'expiry'] as const)(
		(member ? 'member' : 'guest') + ' checkout cannot unlock after %s during the receipt body read',
		async (change) => {
			const { began, reply, finish } = holdReceiptBody()
			const { open, nav, sent, readMark } = fixture((wire) =>
				wire.identify ? new Response(null, { status: 202 }) : reply(),
			)
			const signal = open()
			try {
				if (member) signal.identify('member')
				const pending = signal.track(visit)
				await Promise.race([
					began,
					pending.then(() => {
						throw new Error('Receipt body was not read')
					}),
				])
				if (change === 'withdrawal') {
					signal.setConsent('denied')
					signal.setConsent('analytics_only')
				}
				if (change === 'GPC') nav.globalPrivacyControl = true
				if (change === 'reset') signal.reset()
				if (change === 'subject') {
					signal.identify('other_member')
					if (member) signal.identify('member')
				}
				if (change === 'expiry') jest.spyOn(Date, 'now').mockReturnValue(afterExpiry)
				finish()
				expect(await pending).toBe(true)
				const wire = await checkout(signal)
				expect(wire).not.toHaveProperty('signal_session_id')
				expect(wire).not.toHaveProperty('signal_anonymous_commitment')
				expect(readMark()?.acknowledged).not.toBe(true)
				// An identify already waiting on this exact anonymous beacon can still link it.
				expect(sent).toHaveLength(!member && change === 'subject' ? 2 : 1)
			} finally {
				signal.dispose()
			}
		},
	)
}

function holdAck() {
	let started!: () => void
	let ack!: (response: Response) => void
	const began = new Promise<void>((resolve) => {
		started = resolve
	})
	const result = new Promise<Response>((resolve) => {
		ack = resolve
	})
	return {
		began,
		ack,
		reply: () => {
			started()
			return result
		},
	}
}

test.each([
	'withdrawal',
	'GPC',
	'reset',
	'identify',
	'expiry',
	'dispose',
] as const)('a delayed ACK cannot restore the proof after %s', async (change) => {
	const { ack, began, reply } = holdAck()
	const { sent, session, nav, open, readMark } = fixture((wire) =>
		wire.identify ? new Response(null, { status: 202 }) : reply(),
	)
	const signal = open()
	const pending = signal.track(visit)
	await began
	const stale = readMark()
	expect(stale.acknowledged).toBe(false)
	if (change === 'withdrawal') {
		signal.setConsent('denied')
		signal.setConsent('analytics_only')
	}
	if (change === 'GPC') nav.globalPrivacyControl = true
	if (change === 'reset') signal.reset()
	if (change === 'identify') signal.identify('member')
	if (change === 'expiry') jest.spyOn(Date, 'now').mockReturnValue(afterExpiry)
	if (change === 'dispose') signal.dispose()
	ack(accepted())
	expect(await pending).toBe(true)
	expect(await checkout(signal)).not.toHaveProperty('signal_anonymous_commitment')
	if (change === 'expiry') expect(readMark()).toEqual(stale)
	else expect(session.has(proofKey)).toBe(false)
	if (change === 'identify') {
		expect(sent[1]?.identify).toEqual({
			user_id: 'member',
			anonymous_id: stale.id,
			proof: stale.proof,
		})
	} else expect(sent).toHaveLength(1)
	signal.dispose()
})

test('an ACK for the expired pair cannot acknowledge or overwrite the replacement pair', async () => {
	const old = holdAck()
	const next = holdAck()
	let attempts = 0
	const { sent, open, readMark } = fixture(() => (++attempts === 1 ? old : next).reply())
	const signal = open()
	const before = signal.track(visit)
	await old.began
	jest.spyOn(Date, 'now').mockReturnValue(afterExpiry)
	const after = signal.track(visit)
	await next.began
	const replacement = readMark()
	expect(replacement.acknowledged).toBe(false)
	old.ack(accepted())
	expect(await before).toBe(true)
	expect(readMark()).toEqual(replacement)
	expect(await checkout(signal)).not.toHaveProperty('signal_anonymous_commitment')
	next.ack(accepted())
	expect(await after).toBe(true)
	expect(readMark()).toEqual({ ...replacement, acknowledged: true })
	expect(await checkout(signal)).toHaveProperty(
		'signal_anonymous_commitment',
		digest(replacement.proof),
	)
	expect(sent).toHaveLength(2)
	signal.dispose()
})
