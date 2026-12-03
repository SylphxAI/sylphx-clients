import { afterEach, expect, test } from 'bun:test'
import { createAuthClient } from '../src/auth/client.js'
import {
	prepareSignupAttribution,
	signupAttributionSlot,
	takeSignupAttribution,
} from '../src/auth/signup-attribution.js'
import { beginContinueSignIn } from '../src/sign-in/contract.js'
import { createSignalBrowser } from '../src/signal.js'

const api = 'https://api.example.test'
const site = 'https://app.example.test'
const publishableKey = ['sylphx', 'pk', 'test', 'signup'].join('_')
const email = 'fixture@example.test'
const handle = 'canonical-opaque:signup_1'
const bindingPath = '/v1/events/attribution_bindings'
const field = 'signal_signup_binding_id'
const uuidV4 = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/
const receipt = () =>
	Response.json({ binding_id: handle, expires_at: '2099-01-01T00:00:00Z' }, { status: 201 })
const settled = () => new Promise<void>((resolve) => setTimeout(resolve, 0))
const saved = new Map<string, PropertyDescriptor | undefined>()
const signals: { destroy(): void }[] = []

afterEach(() => {
	for (const signal of signals.splice(0)) signal.destroy()
	for (const [key, value] of saved) {
		if (value) Object.defineProperty(globalThis, key, value)
		else Reflect.deleteProperty(globalThis, key)
	}
	saved.clear()
})

function global(key: string, value: unknown) {
	if (!saved.has(key)) saved.set(key, Object.getOwnPropertyDescriptor(globalThis, key))
	Object.defineProperty(globalThis, key, { configurable: true, value })
}

function storage() {
	const values = new Map<string, string>()
	return {
		getItem: (key: string) => values.get(key) ?? null,
		setItem: (key: string, value: string) => values.set(key, value),
		removeItem: (key: string) => values.delete(key),
	}
}

function fixture(
	binding: (signal: AbortSignal) => Response | Promise<Response> = receipt,
	measurementOrigin: string | null = api,
) {
	const nav = { globalPrivacyControl: false }
	global('navigator', nav)
	global(
		'window',
		Object.assign(new EventTarget(), {
			location: new URL(site + '/start?gclid=discard&email=discard'),
			localStorage: storage(),
			sessionStorage: storage(),
		}),
	)
	const calls: { url: URL; init?: RequestInit; body: Record<string, unknown> }[] = []
	const fetch = (async (input, init) => {
		const url = new URL(String(input), api)
		const body = JSON.parse(String(init?.body ?? '{}')) as Record<string, unknown>
		calls.push({ url, init, body })
		if (url.pathname === bindingPath) return binding(init?.signal as AbortSignal)
		if (url.pathname === '/v1/analytics/events:batch')
			return Response.json({ accepted_events: 1 }, { status: 202 })
		if (url.pathname === '/v1/client/sign-up') return new Response(null, { status: 202 })
		if (url.pathname === '/v1/client/continue/verify')
			return Response.json({ ticket: 'fixture-ticket', expires_in: 60 })
		// These two surfaces are deliberately strict about the unsupported field.
		if (url.pathname === '/v1/client/sign-in/magic-link' || url.pathname.endsWith('/authorize')) {
			return field in body || url.searchParams.has(field)
				? new Response(null, { status: 400 })
				: Response.json({ step: 'email_otp', flow: 'fixture-flow' })
		}
		return Response.json({ step: 'email_otp', flow: 'fixture-flow', expires_in: 600 })
	}) as typeof globalThis.fetch
	return {
		nav,
		fetch,
		calls,
		bindings: () => calls.filter(({ url }) => url.pathname === bindingPath),
		auth: () => createAuthClient({ publishableKey, baseUrl: api, fetch }),
		signal(ingest = true) {
			const signal = createSignalBrowser({
				requireExplicitConsent: true,
				// Manual page view below exposes the exact identities on the wire.
				autocapture: false,
				ingest: ingest
					? {
							apiKey: publishableKey,
							baseUrl: measurementOrigin ?? undefined,
							fetch,
							compression: 'none',
						}
					: undefined,
			})
			signals.push(signal)
			return signal
		},
	}
}

test('default browser measurement and signup use the page even when Auth routes elsewhere', async () => {
	const f = fixture(receipt, null)
	const auth = createAuthClient({
		publishableKey,
		baseUrl: api,
		signalBaseUrl: site,
		fetch: f.fetch,
	})
	const signal = f.signal()
	signal.setConsent('analytics_only')
	expect(await signal.pageView()).toBe(true)
	await settled()
	const batch = f.calls.find(({ url }) => url.pathname === '/v1/analytics/events:batch')
	expect(batch?.url.origin).toBe(site)
	expect(f.bindings()).toHaveLength(1)
	expect(f.bindings()[0]?.url.origin).toBe(site)
	expect((await auth.continue({ email })).step).toBe('email_otp')
	expect(f.calls.at(-1)?.url.origin).toBe(api)
	expect(f.calls.at(-1)?.body[field]).toBe(handle)
})

for (const flow of ['continue', 'password signup', 'OAuth GET'] as const) {
	test(`passes one opaque receipt on ${flow} with consent and never sends client sign_up`, async () => {
		const f = fixture()
		// Exercise both initialization orders.
		const authFirst = flow === 'continue' ? f.auth() : undefined
		const signal = f.signal()
		signal.setConsent('analytics_only')
		const auth = authFirst ?? f.auth()
		await signal.pageView()
		await settled()
		const [binding] = f.bindings()
		expect(f.bindings()).toHaveLength(1)
		expect(binding?.init?.method).toBe('POST')
		expect(new Headers(binding?.init?.headers).get('X-Sylphx-Key')).toBe(publishableKey)
		const batch = f.calls.find(({ url }) => url.pathname === '/v1/analytics/events:batch')
		const [view] = batch?.body.events as {
			event_name: string
			distinct_id: string
			session_id: string
		}[]
		expect(view?.event_name).toBe('page_view')
		expect(binding?.body).toEqual({
			signup_session_id: expect.stringMatching(uuidV4),
			consent: { analytics_storage: 'granted' },
			signal_distinct_id: view?.distinct_id,
			signal_session_id: view?.session_id,
		})

		if (flow === 'continue') {
			expect((await auth.continue({ email })).step).toBe('email_otp')
			expect(f.calls.at(-1)?.body[field]).toBe(handle)
			expect(await auth.continueVerify({ flow: 'fixture-flow', code: '123456' })).toHaveProperty(
				'ticket',
			)
			expect(f.calls.at(-1)?.body).not.toHaveProperty(field)
		} else if (flow === 'password signup') {
			expect(await auth.signUp({ email, password: crypto.randomUUID() })).toEqual({
				accepted: true,
			})
			expect(f.calls.at(-1)?.body[field]).toBe(handle)
		} else {
			const start = new URL(
				auth.oauthStartUrl('custom:fixture', { redirectUrl: 'https://app.example.test/return' }),
			)
			expect(start.pathname).toBe('/v1/client/oauth/custom%3Afixture/start')
			expect(start.searchParams.get(field)).toBe(handle)
			// #19613 preserves the GET value on its verified hosted-provider relay;
			// the browser does not need to fetch or follow the downstream JSON POST.
		}
		expect(
			JSON.stringify(f.calls.filter(({ url }) => url.pathname === '/v1/analytics/events:batch')),
		).not.toContain('"sign_up"')
		expect(
			new URL(auth.oauthStartUrl('google', { redirectUrl: api })).searchParams.has(field),
		).toBe(false)
	})
}

for (const mode of [
	'denied',
	'gpc',
	'absent',
	'no ingest',
	'other key',
	'other origin',
	'slug',
] as const) {
	test(`does not bind or attach attribution when Signal is ${mode}`, async () => {
		const f = fixture()
		f.nav.globalPrivacyControl = mode === 'gpc'
		if (mode !== 'absent')
			f.signal(mode !== 'no ingest').setConsent(mode === 'denied' ? 'denied' : 'granted')
		const auth = createAuthClient({
			...(mode === 'slug'
				? { instance: 'fixture' }
				: { publishableKey: mode === 'other key' ? `${publishableKey}_other` : publishableKey }),
			baseUrl: mode === 'other origin' ? 'https://other.example.test' : api,
			fetch: f.fetch,
		})
		await settled()
		expect((await auth.continue({ email })).step).toBe('email_otp')
		expect(f.calls.at(-1)?.body).not.toHaveProperty(field)
		expect(await auth.signUp({ email, password: crypto.randomUUID() })).toEqual({ accepted: true })
		expect(f.calls.at(-1)?.body).not.toHaveProperty(field)
		expect(
			new URL(auth.oauthStartUrl('google', { redirectUrl: api })).searchParams.has(field),
		).toBe(false)
		expect(f.bindings()).toHaveLength(0)
	})
}

for (const mode of ['500', 'timeout'] as const) {
	test(`can sign up without awaiting attribution (${mode})`, async () => {
		let cancel: AbortController | undefined
		if (mode === 'timeout') {
			cancel = new AbortController()
			const original = AbortSignal.timeout
			global(
				'AbortSignal',
				class extends AbortSignal {
					static timeout(ms: number) {
						return ms === 5_000 && cancel ? cancel.signal : original(ms)
					}
				},
			)
		}
		let startedSignal: AbortSignal | undefined
		const f = fixture((signal) => {
			startedSignal = signal
			return mode === '500' ? new Response(null, { status: 500 }) : new Promise(() => {})
		})
		f.signal().setConsent('granted')
		const auth = f.auth()
		await settled()
		expect(f.bindings()).toHaveLength(1)
		expect(startedSignal?.aborted).toBe(false)
		expect((await auth.continue({ email })).step).toBe('email_otp')
		expect(f.calls.at(-1)?.body).not.toHaveProperty(field)
		if (mode === 'timeout') {
			cancel?.abort()
			expect(startedSignal?.aborted).toBe(true)
			expect(await auth.signUp({ email, password: crypto.randomUUID() })).toEqual({
				accepted: true,
			})
			expect(
				f.calls.find(({ url }) => url.pathname === '/v1/client/sign-up')?.body,
			).not.toHaveProperty(field)
		}
	})
}

for (const revoke of ['denial', 'GPC', 'reset', 'dispose'] as const) {
	test(`invalidates prepared attribution on ${revoke}`, async () => {
		let resolve: (value: Response) => void = () => {}
		const f = fixture(
			() =>
				new Promise((done) => {
					resolve = done
				}),
		)
		const signal = f.signal()
		signal.setConsent('granted')
		const auth = f.auth()
		await settled()
		const first = f.bindings()[0]?.init?.signal
		expect(first?.aborted).toBe(false)
		if (revoke === 'denial') {
			signal.setConsent('denied')
			signal.setConsent('granted')
		} else if (revoke === 'GPC') f.nav.globalPrivacyControl = true
		else if (revoke === 'reset') signal.reset()
		else signal.dispose()
		// A delayed response cannot be adopted even if the user re-granted consent.
		resolve(receipt())
		await settled()
		expect(
			new URL(auth.oauthStartUrl('google', { redirectUrl: api })).searchParams.has(field),
		).toBe(false)
		expect(first?.aborted).toBe(true)
	})
}

test('only the compatible same-origin Continue adapter receives the binding', async () => {
	const f = fixture()
	global('fetch', f.fetch)
	const slot = signupAttributionSlot(publishableKey, api)
	f.signal().setConsent('granted')
	prepareSignupAttribution(slot)
	await settled()
	const takeBinding = () => takeSignupAttribution(slot)
	for (const begin of ['/authorize', '/__auth/authorize', '/v1/client/sign-in/magic-link']) {
		await expect(
			beginContinueSignIn(begin, { email, next: '/' }, takeBinding),
		).resolves.toHaveProperty('step', 'email_otp')
		expect(f.calls.at(-1)?.body).not.toHaveProperty(field)
	}
	await beginContinueSignIn('/auth/begin', { email, next: '/' })
	expect(f.calls.at(-1)?.body).not.toHaveProperty(field)
	await beginContinueSignIn('/auth/begin', { email, next: '/' }, takeBinding)
	expect(f.calls.at(-1)?.body).toEqual({ email, next: '/', [field]: handle })
})
