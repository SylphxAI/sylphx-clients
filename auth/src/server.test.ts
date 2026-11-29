import { expect, mock, test } from 'bun:test'
import { isProvider, providers, safeReturnTo } from './client.js'
import { type AuthFetch, type AuthInstancePin, createSylphxAuthHandler } from './server.js'

const origin = 'https://app.example.test'
const api = 'https://identity.example.test'
const tenant = 'https://auth.example.test'
const mount = `${tenant}/account`
const instance = { id: 'instance-fixture', slug: 'tenant-fixture', environment: 'production' }
const config = {
	instance,
	portal_origin: tenant,
	portal_url: mount,
	methods: { password: true, sign_up: true },
	social: [
		{
			provider: 'apple',
			credentials: 'custom',
			start_url: `${mount}/oauth/apple/start?instance=${instance.slug}`,
		},
	],
}
function handler(fetch: AuthFetch, whiteLabel = true) {
	return createSylphxAuthHandler({
		origin,
		authApiOrigin: api,
		instance,
		fetch,
		...(whiteLabel && { tenantAuthOrigin: tenant }),
	})
}
function post(path: string, body: object = {}, sender = origin) {
	return new Request(origin + path, {
		method: 'POST',
		headers: { origin: sender, 'content-type': 'application/json' },
		body: JSON.stringify(body),
	})
}

test('redirects remain relative after URL canonicalization', () => {
	for (const refused of [
		'https://untrusted.example/',
		'//untrusted.example',
		'/\\untrusted.example',
		'/%2funtrusted.example',
		'/a/..//untrusted.example',
		'/\n/untrusted.example',
		'/%0dfoo',
	]) {
		expect(safeReturnTo(refused, '/home')).toBe('/home')
	}
	expect(safeReturnTo('/keys?page=2&next=%2Fhome#new')).toBe('/keys?page=2&next=%2Fhome#new')
})

test('white-label starts at the discovered pinned mount and exchanges only the app ticket', async () => {
	const calls: URL[] = []
	let appCallback = ''
	let redeemed = false
	const provider = new URL('https://appleid.apple.com/auth/authorize')
	provider.search = new URLSearchParams({
		redirect_uri: `${mount}/oauth/callback`,
		response_mode: 'form_post',
		nonce: 'fixture-nonce',
	}).toString()
	const auth = handler(async (url, init) => {
		calls.push(url)
		expect(new Headers(init.headers).has('cookie')).toBe(false)
		if (url.pathname === '/v1/client/config') return Response.json(config)
		if (url.origin === tenant) {
			expect(url.pathname).toBe('/account/oauth/apple/start')
			expect(init.redirect).toBe('manual')
			expect(url.searchParams.get('instance')).toBe(instance.slug)
			expect(url.searchParams.get('session_mode')).toBe('browser')
			appCallback = url.searchParams.get('redirect_url')!
			return Response.redirect(provider, 303)
		}
		expect(url.href).toBe(`${api}/v1/client/tickets:redeem?instance=${instance.slug}`)
		if (redeemed) return Response.json({}, { status: 401 })
		redeemed = true
		return Response.json({
			user: { id: 'principal-fixture', email_verified: true },
			session: {
				token: 'fixture-session',
				expires_at: new Date(Date.now() + 60_000).toISOString(),
			},
		})
	})
	const cfg = await auth(new Request(`${origin}/auth/config`))
	expect(await cfg.json()).toEqual({
		providers: ['apple'],
		password: true,
		signup: true,
		passkey: false,
		otp: false,
	})
	const start = await auth(
		post('/auth/start/apple', { next: '/account/profile?range=7d#overview' }),
	)
	expect(start.status).toBe(200)
	expect(await start.json()).toEqual({ authorize: provider.href })
	const [set] = start.headers.getSetCookie()
	expect(set).toEndWith('; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=600')
	const cookie = set!.split(';')[0]!
	const callback = new URL(appCallback)
	expect(callback.origin + callback.pathname).toBe(`${origin}/auth/callback`)
	callback.searchParams.set('auth_ticket', 'fixture-ticket')
	const refused = await auth(new Request(callback, { headers: { cookie: `${cookie}; ${cookie}` } }))
	expect(refused.headers.get('location')).toStartWith('/login?error=signin')
	expect(calls).toHaveLength(3)
	const good = await auth(new Request(callback, { headers: { cookie } }))
	expect(good.headers.get('location')).toBe('/account/profile?range=7d#overview')
	expect(good.headers.getSetCookie()[1]).toStartWith(
		'__Host-auth_session=fixture-session; Path=/; Secure; HttpOnly; SameSite=Lax',
	)
	expect(await good.text()).toBe('')
	const replay = await auth(new Request(callback, { headers: { cookie } }))
	expect(replay.headers.getSetCookie()).toHaveLength(1)
})

test('unverified or other-account discovery never causes an outbound portal request', async () => {
	for (const body of [
		{ ...config, portal_origin: 'https://untrusted.example' },
		{
			...config,
			social: [
				{
					...config.social[0],
					start_url: 'https://untrusted.example/account/oauth/apple/start?instance=tenant-fixture',
				},
			],
		},
		{ ...config, instance: { ...instance, id: 'other-fixture' } },
	]) {
		let count = 0
		const auth = handler(async () => {
			count++
			return Response.json(body)
		})
		expect((await auth(post('/auth/start/apple'))).status).toBe(
			body.instance.id === instance.id ? 403 : 503,
		)
		expect(count).toBe(1)
	}
})

test('a pinned provider response with another callback is refused', async () => {
	const auth = handler(async (url) =>
		url.origin === api
			? Response.json(config)
			: Response.redirect(
					`https://appleid.apple.com/auth/authorize?redirect_uri=${encodeURIComponent(`${api}/v1/oidc/callback`)}`,
					303,
				),
	)
	const res = await auth(post('/auth/start/apple'))
	expect(res.status).toBe(503)
	expect(res.headers.getSetCookie()).toEqual([])
})

test('publishable key with an ID pin discovers the tenant before capabilities and auth actions', async () => {
	const publishableKey = 'sylphx_pk_fixture'
	const provider = config.social[0]!.provider
	if (!isProvider(provider)) throw new Error('Invalid provider fixture')
	const calls: string[] = []
	let callback!: URL
	const fetch: AuthFetch = async (url, init) => {
		calls.push(url.pathname)
		expect(url.origin).toBe(api)
		expect(url.searchParams.has('instance')).toBe(false)
		expect(new Headers(init.headers).get('authorization')).toBe(`Bearer ${publishableKey}`)
		switch (url.pathname) {
			case '/v1/client/config':
				return Response.json({
					instance,
					methods: { email_otp: true, passkey: true },
					social: [{ provider, credentials: 'shared' }],
				})
			case `/v1/client/oauth/${provider}/start`:
				callback = new URL(url.searchParams.get('redirect_url')!)
				callback.searchParams.set('auth_ticket', 'fixture-ticket')
				return Response.redirect(providers[provider][1], 303)
			case '/v1/client/tickets:redeem':
				return Response.json({
					user: { id: 'principal-fixture', email_verified: true },
					session: { token: 'fixture-session', expires_at: new Date(Date.now() + 60_000) },
				})
			case '/v1/client/continue':
				return Response.json({ step: 'email_otp', flow: 'a'.repeat(43) })
			default:
				throw new Error('Unexpected request')
		}
	}
	const auth = (pin: AuthInstancePin) =>
		createSylphxAuthHandler({
			origin,
			authApiOrigin: api,
			instance: pin,
			publishableKey,
			fetch,
			directOAuth: true,
			passkeyEnrollment: async () => 'fixture-session',
		})
	const getConfig = () => new Request(`${origin}/auth/config`)
	const start = () => post(`/auth/start/${provider}`, { next: '/account' })
	const email = () => post('/auth/email', { action: 'otp_start', email: 'person@example.test' })
	const matching = auth({ id: instance.id })
	const cfg = await matching(getConfig())
	expect(cfg.status).toBe(200)
	expect(await cfg.json()).toMatchObject({
		providers: [provider],
		otp: true,
		passkeyEnrollment: true,
	})
	const begun = await matching(start())
	expect(begun.status).toBe(200)
	const cookie = begun.headers.getSetCookie()[0]!.split(';')[0]!
	const finish = () => new Request(callback, { headers: { cookie } })
	const completed = await matching(finish())
	expect(completed.headers.get('location')).toBe('/account')
	expect(completed.headers.getSetCookie()[1]).toStartWith('__Host-auth_session=fixture-session;')
	const sent = await matching(email())
	expect(sent.status).toBe(200)
	expect(await sent.json()).toEqual({ flow: 'a'.repeat(43) })
	expect(calls.splice(0)).toEqual([
		'/v1/client/config',
		'/v1/client/config',
		`/v1/client/oauth/${provider}/start`,
		'/v1/client/config',
		'/v1/client/tickets:redeem',
		'/v1/client/config',
		'/v1/client/continue',
	])

	const wrong = auth({ id: 'wrong-org' })
	const direct = new Request(`${origin}/auth/${provider}`, {
		headers: {
			'sec-fetch-site': 'same-origin',
			'sec-fetch-mode': 'navigate',
			'sec-fetch-dest': 'document',
		},
	})
	for (const request of [
		getConfig(),
		start(),
		direct,
		email(),
		post('/auth/passkey/enroll', { action: 'begin' }),
	]) {
		const res = await wrong(request)
		expect(res.status).toBe(503)
		expect(await res.json()).toEqual({ error: 'unavailable' })
		expect(res.headers.getSetCookie()).toEqual([])
		expect(calls.splice(0)).toEqual(['/v1/client/config'])
	}
	const refused = await wrong(finish())
	expect(refused.status).toBe(303)
	expect(refused.headers.get('location')).toStartWith('/login?error=signin')
	expect(refused.headers.getSetCookie()).toHaveLength(1)
	expect(calls.splice(0)).toEqual(['/v1/client/config'])

	expect((await auth(instance)(getConfig())).status).toBe(200)
	for (const pin of [
		{ ...instance, slug: 'wrong-slug' },
		{ ...instance, environment: 'wrong-env' },
	]) {
		expect((await auth(pin)(getConfig())).status).toBe(503)
	}
})

test('malformed pins and key-less ID-only bindings are rejected before fetch', () => {
	const fetch = mock(async () => Response.json({}))
	const options = { origin, authApiOrigin: api, fetch }
	for (const pin of [
		{ id: '' },
		{ id: instance.id, slug: '' },
		{ id: instance.id, environment: '' },
	]) {
		expect(() =>
			createSylphxAuthHandler({ ...options, publishableKey: 'sylphx_pk_fixture', instance: pin }),
		).toThrow(new TypeError('Expected an Auth instance'))
	}
	expect(() => {
		// @ts-expect-error An ID-only pin requires a publishable key; untyped callers are checked too.
		createSylphxAuthHandler({ ...options, instance: { id: instance.id } })
	}).toThrow(new TypeError('Expected an Auth instance'))
	expect(fetch).not.toHaveBeenCalled()
})

test('logout requires the application origin and confirms revocation before clearing cookies', async () => {
	let calls = 0
	const auth = handler(async (url, init) => {
		calls++
		expect(url.href).toBe(`${api}/v1/client/sign-out`)
		expect(init.method).toBe('POST')
		expect(new Headers(init.headers).get('authorization')).toBe('Bearer fixture-session')
		return new Response(null, { status: calls === 1 ? 503 : 204 })
	}, false)
	expect((await auth(post('/auth/logout', {}, tenant))).status).toBe(403)
	expect(calls).toBe(0)
	const req = () =>
		new Request(`${origin}/auth/logout`, {
			method: 'POST',
			headers: { origin, cookie: '__Host-auth_session=fixture-session' },
		})
	const unavailable = await auth(req())
	expect(unavailable.status).toBe(503)
	expect(unavailable.headers.getSetCookie()).toEqual([])
	const signedOut = await auth(req())
	expect(signedOut.status).toBe(204)
	expect(signedOut.headers.getSetCookie()).toEqual([
		'__Host-auth_flow=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0',
		'__Host-auth_session=; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=0',
	])
})
