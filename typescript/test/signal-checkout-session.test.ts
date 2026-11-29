import { afterEach, expect, jest, test } from 'bun:test'
import {
	bindCheckoutAttribution,
	createSignalBrowser,
	type SignalBrowserOptions,
} from '../src/signal.js'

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

function setup(
	sessionId?: string,
	getMetaConsent?: () => 'granted' | 'denied',
	options?: Pick<SignalBrowserOptions, 'session'> & { guest?: boolean },
) {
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
		session: options?.session,
		ingest: { ...binding, sessionId, linkAnonymousForErasure: options?.guest },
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
		if (reason === 'reset') {
			signal.reset()
			await expect(pending).rejects.toMatchObject({ name: 'AbortError' })
			expect(requests).toHaveLength(1)
			return
		}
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

const managedOnly = { bindingMode: 'managed-only' } as const

// Compile-only: managed checkout does not accept caller-supplied Signal IDs.
function checkManagedTypes(browser: ReturnType<typeof createSignalBrowser>) {
	const options = { apiKey: key, ...managedOnly }
	// @ts-expect-error Caller user identifiers are not managed provenance.
	void browser.bindCheckoutAttribution(checkout, { ...options, signalDistinctId: 'caller' })
	// @ts-expect-error Caller session identifiers are not managed provenance.
	void browser.bindCheckoutAttribution(checkout, { ...options, signalSessionId: 'caller' })
}
void checkManagedTypes

test('a guest must ACK the exact current reporting-day session before managed checkout', async () => {
	const { signal, binding, setBeaconReply } = setup(undefined, undefined, {
		guest: true,
		session: { resetAtMidnightTimeZone: 'UTC' },
	})
	const now = jest.spyOn(Date, 'now').mockReturnValue(Date.parse('2026-11-29T23:59:00Z'))
	const options = { ...binding, ...managedOnly }
	try {
		await expect(signal.bindCheckoutAttribution(checkout, options)).rejects.toThrow('provenance')
		await signal.track({ eventName: 'visit' })
		const first = (await requests[0]?.json())?.events[0]
		await signal.bindCheckoutAttribution(checkout, options)
		expect(await requests[1]?.json()).toMatchObject({ signal_session_id: first.session_id })

		now.mockReturnValue(Date.parse('2026-11-30T00:01:00Z'))
		setBeaconReply(() => Response.json({ accepted_events: 0 }, { status: 202 }))
		await signal.track({ eventName: 'visit' })
		const rotated = (await requests[2]?.json())?.events[0]
		expect(rotated.session_id).not.toBe(first.session_id)
		expect(rotated.anonymous_commitment).toBe(first.anonymous_commitment)
		await expect(signal.bindCheckoutAttribution(checkout, options)).rejects.toThrow('provenance')
		expect(requests).toHaveLength(3)

		setBeaconReply(() => Response.json({ accepted_events: 1 }, { status: 202 }))
		await signal.track({ eventName: 'visit' })
		await signal.bindCheckoutAttribution(checkout, options)
		expect(await requests[4]?.json()).toMatchObject({
			signal_session_id: rotated.session_id,
			signal_distinct_id: first.distinct_id,
			signal_anonymous_commitment: first.anonymous_commitment,
		})
	} finally {
		signal.dispose()
	}
})

test('managed checkout rejects raw overrides and a receipt for a different subject', async () => {
	const { signal, binding } = setup()
	const options = { ...binding, ...managedOnly }
	try {
		signal.identify('first_member')
		await signal.track({ eventName: 'visit' })
		for (const override of [
			{ signalDistinctId: 'caller' },
			{ signalSessionId: 'caller' },
			{ signalAnonymousCommitment: 'caller' },
			{ gpc: false },
			{ adPersonalization: 'granted' },
		]) {
			await expect(
				signal.bindCheckoutAttribution(checkout, { ...options, ...override } as never),
			).rejects.toBeInstanceOf(TypeError)
		}
		await expect(bindCheckoutAttribution(checkout, options as never)).rejects.toThrow(
			'createSignalBrowser',
		)
		signal.identify('second_member')
		await expect(signal.bindCheckoutAttribution(checkout, options)).rejects.toThrow('provenance')
		expect(requests).toHaveLength(1)
	} finally {
		signal.dispose()
	}
})

test('managed ad personalization denial preserves measurement and the consented click timestamp', async () => {
	const { signal, binding } = setup(undefined, () => 'granted')
	const now = jest.spyOn(Date, 'now')
	const firstSeenAt = Date.parse('2026-11-29T11:00:00Z')
	const options = {
		...binding,
		...managedOnly,
		adPersonalization: 'denied',
		pageLocation: new URL('https://store.example/landing'),
	} as const
	try {
		now.mockReturnValue(firstSeenAt - 1000)
		signal.capture() // analytics-only: not eligible to collect the click.
		now.mockReturnValue(firstSeenAt)
		signal.setConsent('granted')
		signal.identify('member')
		await signal.track({ eventName: 'visit' })
		const beacon = (await requests[0]?.json())?.events[0]
		now.mockReturnValue(firstSeenAt + 1000)
		await signal.bindCheckoutAttribution(checkout, options)
		const body = await requests[1]?.json()
		expect(body).toMatchObject({
			consent: {
				analytics_storage: 'granted',
				ad_storage: 'granted',
				ad_user_data: 'granted',
				ad_personalization: 'denied',
				meta_capi: 'granted',
			},
			signal_session_id: beacon.session_id,
			gclid: 'adClick',
			gclid_first_seen_at: firstSeenAt,
		})
		expect(body).not.toHaveProperty('signal_distinct_id')
	} finally {
		signal.dispose()
	}
})

test.each([
	'per-bind GPC',
	'browser GPC',
	'trusted refusal',
] as const)('managed checkout does not grant on %s', async (reason) => {
	const { signal, navigator, binding } = setup(undefined, () => 'granted', { guest: true })
	const options = {
		...binding,
		...managedOnly,
		pageLocation: new URL('https://store.example/landing'),
	}
	try {
		signal.setConsent('granted')
		await expect(
			signal.bindCheckoutAttribution(checkout, { ...options, gpc: true }),
		).rejects.toThrow('provenance')
		expect(requests).toHaveLength(0)
		await signal.track({ eventName: 'visit' })
		if (reason === 'per-bind GPC') {
			Object.defineProperty(document, 'cookie', {
				get: () => {
					throw new Error('read denied cookie')
				},
			})
			await signal.bindCheckoutAttribution(checkout, { ...options, gpc: true })
			expect(await requests[1]?.json()).toEqual({
				checkout_session_id: checkout.checkoutSessionId,
				consent: {
					analytics_storage: 'denied',
					ad_storage: 'denied',
					ad_user_data: 'denied',
					ad_personalization: 'denied',
					meta_capi: 'denied',
				},
				gpc: true,
			})
		} else {
			if (reason === 'browser GPC') navigator.globalPrivacyControl = true
			else signal.setConsent('denied')
			await expect(signal.bindCheckoutAttribution(checkout, options)).rejects.toThrow('provenance')
			expect(requests).toHaveLength(1)
		}
	} finally {
		signal.dispose()
	}
})
