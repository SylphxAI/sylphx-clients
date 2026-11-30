import { expect, spyOn, test } from 'bun:test'
import { type AuthFetch, createSylphxAuthHandler, exchangeManagementSession } from './server.js'

const origin = 'https://app.example.test'
const api = 'https://auth.example.test'
const instance = { id: 'test-org', slug: 'test-org', environment: 'production' }
const privateEmail = 'private@example.test'
const privateProof = 'fixture-private-proof'
const privateQuery = 'fixture-private-query'
const privateCookie = 'fixture-private-cookie'

function post(path: string, body: object) {
	return new Request(origin + path, {
		method: 'POST',
		headers: { origin, 'content-type': 'application/json', cookie: `private=${privateCookie}` },
		body: JSON.stringify(body),
	})
}

test('login reports the first failing step, never request data, response details, or raw exceptions', async () => {
	const log = spyOn(console, 'warn').mockImplementation(() => undefined)
	try {
		for (const [step, status, code] of [
			['oauth_callback', null, 'flow_missing'],
			['oauth_callback', null, 'upstream_auth_error'],
			['ticket_redeem', 401, 'upstream_refused'],
			['oauth_authorize', 403, 'legal_consent_required'],
			['oauth_token', null, 'request_failed'],
			['identity_exchange', 409, 'identity_org_ambiguous'],
			['identity_exchange', 200, 'invalid_response'],
			['email_bridge', null, 'request_failed'],
		] as const) {
			let callback = ''
			const fetch: AuthFetch = async (url, init) => {
				switch (url.pathname) {
					case '/v1/client/config':
						return Response.json({
							instance,
							methods: { password: true },
							social: [{ provider: 'google', credentials: 'shared' }],
						})
					case '/v1/client/oauth/google/start':
						callback = url.searchParams.get('redirect_url')!
						return Response.redirect('https://accounts.google.com/o/oauth2/v2/auth', 303)
					case '/v1/client/tickets:redeem':
						if (step === 'ticket_redeem')
							return Response.json({ error: privateProof, email: privateEmail }, { status: 401 })
						return Response.json({
							user: { id: 'fixture-user', email: privateEmail, email_verified: true },
							session: { token: privateProof },
						})
					case '/v1/oauth/authorize':
						if (step === 'oauth_authorize')
							return Response.json({ error: code, detail: privateEmail }, { status: 403 })
						return Response.json({
							code: privateProof,
							state: JSON.parse(String(init.body)).state,
							consent_required: false,
						})
					case '/v1/oauth/token':
						if (step === 'oauth_token') throw new Error(privateProof + privateQuery)
						return Response.json({ token_type: 'Bearer', access_token: privateProof })
					case '/v1/auth/identity-exchange':
						expect(JSON.parse(String(init.body)).browser_session).toBe(true)
						return status === 409
							? Response.json(
									{ error: { code, detail: privateEmail }, orgs: [privateQuery] },
									{ status },
								)
							: Response.json({ access_token: privateProof })
					case '/v1/client/sign-in/password':
						throw new Error(privateEmail + privateCookie)
					default:
						throw new Error('Unexpected upstream')
				}
			}
			const auth = createSylphxAuthHandler({
				origin,
				authApiOrigin: api,
				instance,
				fetch,
				session: {
					issue: (identity, request) =>
						exchangeManagementSession({
							request,
							apiOrigin: api,
							redirectUri: `${origin}/auth/callback`,
							clientId: 'fixture-client',
							session: identity.token,
							sessionCookie: '__Host-app',
							refreshCookie: '__Host-refresh',
							fetch,
							browserSession: true,
						}),
					logout: async () => new Response(null, { status: 204 }),
				},
			})
			log.mockClear()
			if (step === 'email_bridge') {
				const res = await auth(
					post('/auth/email', { action: 'password', email: privateEmail, password: privateProof }),
				)
				expect(res.status).toBe(503)
				expect(await res.json()).toEqual({ error: 'unavailable' })
			} else {
				const start = await auth(post('/auth/start/google', {}))
				expect(start.status).toBe(200)
				const url = new URL(callback)
				url.searchParams.set('auth_ticket', privateProof)
				if (code === 'upstream_auth_error') url.searchParams.set('auth_error', privateQuery)
				const cookie = start.headers.getSetCookie()[0]!.split(';')[0]!
				const res = await auth(
					new Request(url, {
						headers:
							code === 'flow_missing' ? {} : { cookie: `${cookie}; private=${privateCookie}` },
					}),
				)
				expect(res.status).toBe(303)
				expect(res.headers.get('location')).toBe('/login?error=signin&next=%2F')
				expect(res.headers.getSetCookie()).toHaveLength(1)
			}
			const provider = step === 'email_bridge' || code === 'flow_missing' ? null : 'google'
			// Check the entire emitted data, not just presence of selected keys.
			expect(log.mock.calls).toEqual([
				[JSON.stringify({ step, provider, http_status: status, error_code: code })],
			])
		}
	} finally {
		log.mockRestore()
	}
})
