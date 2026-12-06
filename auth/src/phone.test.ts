import { expect, test } from 'bun:test'
import { type AuthFetch, createSylphxAuthHandler, type SylphxAuthOptions } from './server.js'

const origin = 'https://app.example.test'
const api = 'https://identity.example.test'
const instance = { id: 'phone-fixture', slug: 'fixture', environment: 'test' }
const route = '/account/auth/phone'
const flow = 'F'.repeat(43)
const phone = '+14155550100'
const code = '000123'
const credential = 'fixture-session'
const secret = 'sylphx_sk_fixture-only'
const config = { instance, methods: { sms_otp: true } }
const start = { action: 'start', phone, captchaToken: 'fixture-captcha' }
const verify = { action: 'verify', flow, code, next: '//other.example/' }
const post = (body: object, requestOrigin = origin) =>
	new Request(origin + route, {
		method: 'POST',
		headers: {
			origin: requestOrigin,
			'content-type': 'application/json',
			'user-agent': 'fixture-browser',
		},
		body: JSON.stringify(body),
	})
const setup = (fetch: AuthFetch, options: Partial<SylphxAuthOptions> = {}) =>
	createSylphxAuthHandler({
		origin,
		authApiOrigin: api,
		instance,
		routePrefix: '/account/auth',
		fetch,
		...options,
	} as SylphxAuthOptions)

for (const mode of ['browser', 'server'] as const) {
	test(`SMS passes the exact scoped challenge through MFA in ${mode} mode`, async () => {
		const calls: string[] = []
		const session = { token: credential, expires_at: Math.floor(Date.now() / 1000) + 60 }
		const auth = setup(
			async (url, init) => {
				const headers = new Headers(init.headers)
				expect(url.origin).toBe(api)
				expect(url.searchParams.get('instance')).toBe(instance.slug)
				expect(headers.get('user-agent')).toBe('fixture-browser')
				calls.push(url.pathname)
				if (url.pathname === '/v1/client/config') return Response.json(config)
				const body = JSON.parse(String(init.body))
				if (url.pathname === '/v1/client/sign-in/phone') {
					expect(body).toEqual({ phone, session_mode: mode, captcha_token: 'fixture-captcha' })
					return Response.json({ step: 'sms_otp', flow, expires_in: 600, phone })
				}
				if (url.pathname.endsWith('/verify')) {
					if (!body.factor_proofs) {
						expect(body).toEqual({ flow, code })
						return Response.json({ code: 'mfa_required' }, { status: 401 })
					}
					expect(body).toEqual({
						flow,
						code,
						factor_proofs: [
							{ factor_type: 'recovery_code', factor_id: '', response: 'fixture-factor' },
						],
					})
					return Response.json(
						mode === 'server'
							? { ticket: 'fixture-ticket' }
							: {
									session,
									user: { id: 'fixture-user', phone_verified: true, email_verified: false },
								},
					)
				}
				expect(url.pathname).toBe('/v1/client/tickets:redeem')
				expect(headers.get('authorization')).toBe(`Bearer ${secret}`)
				expect(body).toEqual({ ticket: 'fixture-ticket' })
				return Response.json({ session, user: { id: 'fixture-user', email_verified: false } })
			},
			{ smsOtp: true, ...(mode === 'server' && { sessionMode: 'server', sessionSecret: secret }) },
		)
		const discovered = await auth(
			new Request(`${origin}/account/auth/config`, {
				headers: { 'user-agent': 'fixture-browser' },
			}),
		)
		expect((await discovered.json()).smsOtp).toBe(true)
		const begun = await auth(post(start))
		expect(await begun.json()).toEqual({ step: 'sms_otp', flow })
		expect(begun.headers.get('set-cookie')).toBeNull()
		const mfa = await auth(post(verify))
		expect(await mfa.json()).toEqual({ step: 'mfa' })
		expect(mfa.headers.get('set-cookie')).toBeNull()
		const done = await auth(post({ ...verify, factor: 'fixture-factor', method: 'recovery_code' }))
		expect(await done.json()).toEqual({ next: '/' })
		expect(done.headers.get('cache-control')).toBe('private, no-store')
		expect(done.headers.get('set-cookie')).toContain(
			`__Host-auth_session=${credential}; Path=/; Secure; HttpOnly; SameSite=Lax`,
		)
		expect(calls.filter((path) => path === '/v1/client/tickets:redeem')).toHaveLength(
			mode === 'server' ? 1 : 0,
		)
	})
}

test('SMS refuses cross-origin, default-off, disabled, and unpinned-instance requests before send', async () => {
	let calls = 0
	let response: object = { ...config, methods: { sms_otp: false } }
	const fetch: AuthFetch = async (url) => {
		calls++
		expect(url.pathname).toBe('/v1/client/config')
		return Response.json(response)
	}
	expect((await setup(fetch)(post(start))).status).toBe(403)
	expect((await setup(fetch, { smsOtp: true, allowedMethods: ['otp'] })(post(start))).status).toBe(
		403,
	)
	const auth = setup(fetch, { smsOtp: true })
	expect((await auth(post(start, 'https://other.example.test'))).status).toBe(403)
	expect(calls).toBe(0)
	expect((await auth(post(start))).status).toBe(403)
	response = { ...config, instance: { ...instance, id: 'different-instance' } }
	expect((await auth(post(start))).status).toBe(503)
	expect(calls).toBe(2)
})

test('SMS refuses a malformed proof and preserves throttling without returning upstream details', async () => {
	const auth = setup(
		async (url) => {
			if (url.pathname === '/v1/client/config') return Response.json(config)
			if (url.pathname.endsWith('/verify'))
				return Response.json({
					session: { token: credential, expires_at: 4e9 },
					user: { id: 'fixture', email_verified: true },
				})
			return Response.json({ phone }, { status: 429, headers: { 'Retry-After': '60' } })
		},
		{ smsOtp: true },
	)
	const limited = await auth(post(start))
	expect(limited.status).toBe(429)
	expect(limited.headers.get('retry-after')).toBe('60')
	expect(await limited.json()).toEqual({ error: 'try_later' })
	const rejected = await auth(post(verify))
	expect(rejected.status).toBe(502)
	expect(rejected.headers.get('set-cookie')).toBeNull()
	expect(await rejected.json()).toEqual({ error: 'session_unavailable' })
})
