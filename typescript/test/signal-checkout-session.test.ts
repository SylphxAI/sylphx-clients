import { afterEach, expect, jest, test } from 'bun:test'
import { createSignalBrowser } from '../src/signal.js'

const key = ['sylphx', 'pk', 'test'].join('_')
const checkout = { checkoutSessionId: 'checkout_fixture' }
const consentSlot = 'sylphx.signal.v1.consent'
const sessionSlot = 'sylphx.signal.v1.session'
const requests: Request[] = []
const original = new Map<string, PropertyDescriptor | undefined>()

function stub(name: string, value: unknown) {
	original.set(name, Object.getOwnPropertyDescriptor(globalThis, name))
	Object.defineProperty(globalThis, name, { configurable: true, value })
}

afterEach(() => {
	for (const [name, desc] of original) {
		if (desc) Object.defineProperty(globalThis, name, desc)
		else Reflect.deleteProperty(globalThis, name)
	}
	original.clear()
	requests.length = 0
	jest.restoreAllMocks()
})

function setup(sessionId?: string, getMetaConsent?: () => 'granted' | 'denied') {
	function memoryStorage(entries?: [string, string][]) {
		const data = new Map(entries)
		return {
			getItem: (name: string) => data.get(name) ?? null,
			setItem: (name: string, value: string) => {
				data.set(name, value)
			},
			removeItem: (name: string) => {
				data.delete(name)
			},
		}
	}
	const sessionStorage = memoryStorage()
	const location = { href: 'https://store.example/landing?utm_source=launch&gclid=adClick' }
	stub(
		'window',
		Object.assign(new EventTarget(), {
			location,
			sessionStorage,
			localStorage: memoryStorage([[consentSlot, 'analytics_only']]),
		}),
	)
	const navigator = { globalPrivacyControl: false }
	stub('navigator', navigator)
	stub('document', { cookie: '' })
	let beaconReply = () => Response.json({ accepted_events: 1 }, { status: 202 })
	let checkoutStatus = 201
	const fetcher: typeof fetch = Object.assign(
		async (...[url, init]: Parameters<typeof fetch>) => {
			const request = new Request(url, init)
			requests.push(request)
			if (new URL(request.url).pathname === '/v1/events/attribution_bindings') {
				return Response.json(
					{
						binding_id: 'binding_fixture',
						checkout_session_id: checkout.checkoutSessionId,
						processor_session_id: null,
						expires_at: '2030-01-01T00:00:00Z',
					},
					{ status: checkoutStatus },
				)
			}
			return beaconReply()
		},
		{ preconnect: fetch.preconnect },
	)
	const binding = { apiKey: key, fetch: fetcher }
	const signal = createSignalBrowser({
		requireExplicitConsent: true,
		getMetaConsent,
		ingest: { ...binding, sessionId },
	})
	return {
		signal,
		location,
		sessionStorage,
		navigator,
		binding,
		setBeaconStatus(value: number) {
			beaconReply = () => new Response(null, { status: value })
		},
		setBeaconReply(reply: () => Response) {
			beaconReply = reply
		},
		setCheckoutStatus(value: number) {
			checkoutStatus = value
		},
	}
}

test('checkout carries consented landing UTMs using the public page URL without a guest mark', async () => {
	const { signal, location, sessionStorage, binding } = setup()
	const pageLocation = new URL('https://store.example/landing?private=value#hidden')
	try {
		location.href = 'https://store.example/checkout'
		await signal.bindCheckoutAttribution(checkout, { ...binding, pageLocation })
		const body = await requests[0]?.json()
		expect(body).toMatchObject({
			checkout_session_id: checkout.checkoutSessionId,
			page_location: 'https://store.example/landing?utm_source=launch',
			consent: { analytics_storage: 'granted', ad_storage: 'denied' },
		})
		for (const field of [
			'gclid',
			'signal_distinct_id',
			'signal_session_id',
			'signal_anonymous_commitment',
		]) {
			expect(body).not.toHaveProperty(field)
		}
		expect(requests).toHaveLength(1)
		expect(sessionStorage.getItem(sessionSlot)).toBeNull()
	} finally {
		signal.dispose()
	}
})

test('checkout sends only the managed session after a consented member beacon', async () => {
	const { signal, sessionStorage, binding } = setup()
	try {
		expect(signal.identify('caller_member')).toBe(true)
		expect(await signal.track({ eventName: 'visit' })).toBe(true)
		const sessionId = (await requests[0]?.json())?.events[0].session_id
		const before = sessionStorage.getItem(sessionSlot)
		await expect(
			signal.bindCheckoutAttribution(checkout, {
				...binding,
				signalSessionId: sessionId,
			}),
		).rejects.toThrow('signal_distinct_id_required')
		await signal.bindCheckoutAttribution(checkout, binding)
		const body = await requests[1]?.json()
		expect(sessionId).toBeString()
		expect(body).toMatchObject({
			checkout_session_id: checkout.checkoutSessionId,
			signal_session_id: sessionId,
		})
		expect(body).not.toHaveProperty('signal_distinct_id')
		expect(body).not.toHaveProperty('signal_anonymous_commitment')
		expect(sessionStorage.getItem(sessionSlot)).toBe(before)
		expect(requests).toHaveLength(2)
	} finally {
		signal.dispose()
	}
})

test('a shared storage slot does not prove a beacon for another browser instance or scope', async () => {
	const { signal, binding } = setup()
	const otherBinding = { ...binding, baseUrl: 'https://other.example', apiKey: `${key}_other` }
	const other = createSignalBrowser({ requireExplicitConsent: true, ingest: otherBinding })
	try {
		signal.identify('member')
		other.identify('member')
		expect(await signal.track({ eventName: 'visit' })).toBe(true)
		const sessionId = (await requests[0]?.json())?.events[0].session_id
		expect(sessionId).toBeString()
		await signal.bindCheckoutAttribution(checkout, { ...binding, apiKey: otherBinding.apiKey })
		await signal.bindCheckoutAttribution(checkout, { ...binding, baseUrl: otherBinding.baseUrl })
		await other.bindCheckoutAttribution(checkout, otherBinding)
		for (const request of requests.slice(1))
			expect(await request.json()).not.toHaveProperty('signal_session_id')
		expect(await other.track({ eventName: 'visit' })).toBe(true)
		await other.bindCheckoutAttribution(checkout, otherBinding)
		expect(await requests[5]?.json()).toHaveProperty('signal_session_id', sessionId)
		expect(requests).toHaveLength(6)
	} finally {
		other.dispose()
		signal.dispose()
	}
})

test.each([
	'failed beacon',
	'guest beacon',
	'manual session',
	'processor only',
	'expired',
	'changed slot',
	'changed subject',
	'reset',
] as const)('checkout omits the managed session after %s', async (reason) => {
	const { signal, binding, sessionStorage, setBeaconStatus } = setup(
		reason === 'manual session' ? 'explicit_session' : undefined,
	)
	try {
		if (reason !== 'guest beacon') signal.identify('first_member')
		if (reason === 'failed beacon') setBeaconStatus(400)
		expect(await signal.track({ eventName: 'visit' })).toBe(reason !== 'failed beacon')
		if (reason === 'guest beacon') signal.identify('first_member')
		const pending = signal.bindCheckoutAttribution(
			reason === 'processor only' ? { processorSessionId: 'processor_fixture' } : checkout,
			binding,
		)
		if (reason === 'expired') jest.spyOn(Date, 'now').mockReturnValue(Date.now() + 31 * 60_000)
		if (reason === 'changed slot')
			sessionStorage.setItem(
				sessionSlot,
				JSON.stringify({ id: 'other_session', timestamp: Date.now() }),
			)
		if (reason === 'changed subject') signal.identify('second_member')
		if (reason === 'reset') signal.reset()
		await pending
		expect(await requests[1]?.json()).not.toHaveProperty('signal_session_id')
		expect(requests).toHaveLength(2)
	} finally {
		signal.dispose()
	}
})

test('an old backend rejects the session-only request without a second POST', async () => {
	const { signal, binding, setCheckoutStatus } = setup()
	try {
		signal.identify('member')
		expect(await signal.track({ eventName: 'visit' })).toBe(true)
		setCheckoutStatus(400)
		await expect(signal.bindCheckoutAttribution(checkout, binding)).rejects.toThrow('HTTP 400')
		expect(await requests[1]?.json()).toHaveProperty('signal_session_id')
		expect(requests).toHaveLength(2)
	} finally {
		signal.dispose()
	}
})

test.each([
	'denial',
	'GPC',
] as const)('checkout strips the session and landing touch on %s', async (cause) => {
	const { signal, navigator, binding } = setup()
	try {
		signal.identify('member')
		expect(await signal.track({ eventName: 'visit' })).toBe(true)
		const pending = signal.bindCheckoutAttribution(checkout, {
			...binding,
			pageLocation: new URL('https://store.example/landing'),
		})
		if (cause === 'denial') signal.setConsent('denied')
		else navigator.globalPrivacyControl = true
		await pending
		const body = await requests[1]?.json()
		expect(body).toMatchObject({ consent: { analytics_storage: 'denied' } })
		for (const field of [
			'page_location',
			'signal_session_id',
			'signal_distinct_id',
			'signal_anonymous_commitment',
		]) {
			expect(body).not.toHaveProperty(field)
		}
		expect(requests).toHaveLength(2)
	} finally {
		signal.dispose()
	}
})

test('a reset during serialization prevents sending a stale member session', async () => {
	const { signal, binding } = setup()
	try {
		signal.identify('member')
		expect(await signal.track({ eventName: 'visit' })).toBe(true)
		Object.defineProperty(document, 'cookie', {
			get: () => {
				signal.reset()
				return ''
			},
		})
		await expect(signal.bindCheckoutAttribution(checkout, binding)).rejects.toThrow(
			'Session changed',
		)
		expect(requests).toHaveLength(1)
	} finally {
		signal.dispose()
	}
})

test.each([
	'Meta withdrawal',
	'GPC',
] as const)('checkout aborts the managed POST on %s during the cookie snapshot', async (cause) => {
	let meta: 'granted' | 'denied' = 'granted'
	const { signal, navigator, binding } = setup(undefined, () => meta)
	try {
		signal.setConsent('granted')
		signal.identify('member')
		expect(await signal.track({ eventName: 'visit' })).toBe(true)
		Object.defineProperty(document, 'cookie', {
			get: () => {
				if (cause === 'GPC') navigator.globalPrivacyControl = true
				else meta = 'denied'
				return ''
			},
		})
		await expect(signal.bindCheckoutAttribution(checkout, binding)).rejects.toMatchObject({
			name: 'AbortError',
		})
		expect(requests).toHaveLength(1)
	} finally {
		signal.dispose()
	}
})
