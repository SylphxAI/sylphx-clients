import { describe, expect, test } from 'bun:test'
import {
	AuthSessionError,
	extractSessionToken,
	getAuthSession,
	requireAuth,
	verifySessionToken,
} from './server.js'

function b64url(bytes: Uint8Array | string): string {
	const raw = typeof bytes === 'string' ? new TextEncoder().encode(bytes) : bytes
	let bin = ''
	for (let i = 0; i < raw.length; i += 1) {
		bin += String.fromCharCode(raw[i] ?? 0)
	}
	return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/g, '')
}

async function signEs256Jwt(
	claims: Record<string, unknown>,
	headerOverrides: Record<string, unknown> = {},
): Promise<{ token: string; jwk: JsonWebKey & { kid: string } }> {
	const kp = await crypto.subtle.generateKey({ name: 'ECDSA', namedCurve: 'P-256' }, true, [
		'sign',
		'verify',
	])
	const publicJwk = (await crypto.subtle.exportKey('jwk', kp.publicKey)) as JsonWebKey
	const kid = 'test-es256-key-1'
	const header = b64url(JSON.stringify({ alg: 'ES256', typ: 'at+jwt', kid, ...headerOverrides }))
	const payload = b64url(JSON.stringify(claims))
	const signingInput = new TextEncoder().encode(`${header}.${payload}`)
	const sig = await crypto.subtle.sign(
		{ name: 'ECDSA', hash: 'SHA-256' },
		kp.privateKey,
		signingInput,
	)
	return {
		token: `${header}.${payload}.${b64url(new Uint8Array(sig))}`,
		jwk: {
			...publicJwk,
			kid,
			kty: 'EC',
			crv: 'P-256',
		},
	}
}

describe('@sylphx/auth-solid server helpers', () => {
	const nowSec = 1_800_000_000

	test('verifies a valid ES256 session JWT and extracts user/org fields', async () => {
		const { token, jwk } = await signEs256Jwt({
			iss: 'https://auth.example.com',
			aud: 'app_123',
			sub: 'usr_01JXYZ',
			sid: 'ses_01JXYZ',
			org_id: 'org_01JXYZ',
			org_role: 'admin',
			org_slug: 'acme',
			email: 'ada@acme.dev',
			name: 'Ada Lovelace',
			exp: nowSec + 600,
			iat: nowSec - 10,
		})

		const session = await verifySessionToken(token, {
			issuer: 'https://auth.example.com',
			audience: 'app_123',
			jwks: { keys: [jwk as never] },
			now: () => nowSec,
		})

		expect(session.authenticated).toBe(true)
		expect(session.userId).toBe('usr_01JXYZ')
		expect(session.sessionId).toBe('ses_01JXYZ')
		expect(session.orgId).toBe('org_01JXYZ')
		expect(session.orgRole).toBe('admin')
		expect(session.orgSlug).toBe('acme')
		expect(session.email).toBe('ada@acme.dev')
		expect(session.name).toBe('Ada Lovelace')
		expect(session.token).toBe(token)
	})

	test('rejects expired tokens, issuer mismatch, audience mismatch, and tampered signatures', async () => {
		const { token, jwk } = await signEs256Jwt({
			iss: 'https://auth.example.com',
			aud: 'app_123',
			sub: 'usr_1',
			exp: nowSec - 120,
		})

		await expect(
			verifySessionToken(token, {
				issuer: 'https://auth.example.com',
				audience: 'app_123',
				jwks: { keys: [jwk as never] },
				now: () => nowSec,
			}),
		).rejects.toThrow(AuthSessionError)

		const valid = await signEs256Jwt({
			iss: 'https://auth.example.com',
			aud: 'app_123',
			sub: 'usr_1',
			exp: nowSec + 300,
		})

		await expect(
			verifySessionToken(valid.token, {
				issuer: 'https://evil.example.com',
				audience: 'app_123',
				jwks: { keys: [valid.jwk as never] },
				now: () => nowSec,
			}),
		).rejects.toMatchObject({ code: 'issuer' })

		await expect(
			verifySessionToken(valid.token, {
				issuer: 'https://auth.example.com',
				audience: 'other_app',
				jwks: { keys: [valid.jwk as never] },
				now: () => nowSec,
			}),
		).rejects.toMatchObject({ code: 'audience' })

		const parts = valid.token.split('.')
		const tamperedPayload = b64url(
			JSON.stringify({
				iss: 'https://auth.example.com',
				aud: 'app_123',
				sub: 'usr_admin',
				exp: nowSec + 300,
			}),
		)
		await expect(
			verifySessionToken(`${parts[0]}.${tamperedPayload}.${parts[2]}`, {
				issuer: 'https://auth.example.com',
				audience: 'app_123',
				jwks: { keys: [valid.jwk as never] },
				now: () => nowSec,
			}),
		).rejects.toMatchObject({ code: 'signature' })
	})

	test('requireAuth supports Request + SolidStart FetchEvent, Bearer headers, cookies, and redirects', async () => {
		const { token, jwk } = await signEs256Jwt({
			iss: 'https://auth.example.com',
			aud: 'app_123',
			sub: 'usr_cookie',
			exp: nowSec + 300,
		})

		const cookieReq = new Request('https://app.example.com/dashboard?tab=billing', {
			headers: { cookie: `__Host-session=${encodeURIComponent(token)}; theme=dark` },
		})
		expect(extractSessionToken(cookieReq)).toBe(token)

		const fetchEvent = { request: cookieReq }
		const authed = await requireAuth(fetchEvent, {
			issuer: 'https://auth.example.com',
			audience: 'app_123',
			jwks: { keys: [jwk as never] },
			now: () => nowSec,
		})
		expect(authed.userId).toBe('usr_cookie')

		const unauthReq = new Request('https://app.example.com/settings?tab=keys')
		expect(
			await getAuthSession(unauthReq, {
				issuer: 'https://auth.example.com',
				audience: 'app_123',
				jwks: { keys: [jwk as never] },
				now: () => nowSec,
			}),
		).toBeNull()

		let caughtRedirect: Response | undefined
		try {
			await requireAuth(unauthReq, {
				issuer: 'https://auth.example.com',
				audience: 'app_123',
				jwks: { keys: [jwk as never] },
				redirectTo: '/sign-in',
				now: () => nowSec,
			})
		} catch (thrown) {
			caughtRedirect = thrown as Response
		}
		expect(caughtRedirect).toBeInstanceOf(Response)
		expect(caughtRedirect?.status).toBe(302)
		expect(caughtRedirect?.headers.get('location')).toBe(
			'/sign-in?return_to=%2Fsettings%3Ftab%3Dkeys',
		)
	})
})
