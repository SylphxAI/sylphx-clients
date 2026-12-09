/**
 * SolidStart / Web-standard server & SSR authentication helpers for `@sylphx/auth-solid`.
 *
 * Uses strictly WebCrypto (`crypto.subtle`) and Fetch Request/Response APIs with zero `node:*`
 * imports so `@sylphx/auth-solid` bundles cleanly across browsers, SSR, Cloudflare Workers, Bun, and Node.
 */

export type AuthVerifyErrorCode =
	| 'malformed'
	| 'algorithm'
	| 'unknown_key'
	| 'signature'
	| 'expired'
	| 'issuer'
	| 'audience'
	| 'keys'
	| 'missing_token'
	| 'unauthorized'

/** Thrown when session token extraction or JWT verification fails. */
export class AuthSessionError extends Error {
	readonly code: AuthVerifyErrorCode
	readonly status: number

	constructor(code: AuthVerifyErrorCode, message: string, status = 401) {
		super(message)
		this.name = 'AuthSessionError'
		this.code = code
		this.status = status
	}
}

export interface AuthJwk {
	readonly kid?: string
	readonly kty: string
	readonly crv?: string
	readonly x?: string
	readonly y?: string
	readonly alg?: string
	readonly use?: string
}

export interface AuthJwks {
	readonly keys: readonly AuthJwk[]
}

export interface VerifySessionOptions {
	issuer: string
	audience: string | readonly string[]
	jwksUrl?: string | undefined
	jwks?: AuthJwks | undefined
	leewaySeconds?: number | undefined
	typ?: string | undefined
	fetch?: typeof fetch | undefined
	now?: (() => number) | undefined
}

export interface VerifiedAuthSession {
	readonly authenticated: true
	readonly userId: string
	readonly sessionId: string | undefined
	readonly orgId: string | undefined
	readonly orgRole: string | undefined
	readonly orgSlug: string | undefined
	readonly email: string | undefined
	readonly name: string | undefined
	readonly token: string
	readonly expiresAt: number | undefined
	readonly claims: Readonly<Record<string, unknown>>
}

export interface RequireAuthOptions extends VerifySessionOptions {
	/** Custom cookie name checked before standard Sylphx session cookie names. */
	cookieName?: string | undefined
	/** When set, throws a `302` redirect `Response` on missing/invalid sessions instead of `AuthSessionError`. */
	redirectTo?: string | undefined
	/** Query parameter name used to preserve the requested pathname when redirecting (default `'return_to'`). */
	returnToParam?: string | undefined
}

export type AuthRequestSource = Request | { readonly request: Request }

const DEFAULT_COOKIE_NAMES = ['__Host-session', '__Host-auth_session', 'sylphx_session', 'session']
const jwksCache = new Map<string, { keys: AuthJwks; fetchedAt: number }>()
const KEY_CACHE_TTL_MS = 10 * 60 * 1000
const UNKNOWN_KID_REFETCH_COOLDOWN_MS = 30 * 1000

function base64UrlToBytes(segment: string, label: string): Uint8Array {
	const normalized = segment.replace(/-/g, '+').replace(/_/g, '/')
	const padLength = (4 - (normalized.length % 4)) % 4
	try {
		const binary = atob(normalized + '='.repeat(padLength))
		const bytes = new Uint8Array(binary.length)
		for (let i = 0; i < binary.length; i += 1) {
			bytes[i] = binary.charCodeAt(i)
		}
		return bytes
	} catch {
		throw new AuthSessionError('malformed', `invalid base64url in JWT ${label}`)
	}
}

function decodeJwtPart(segment: string, label: string): Record<string, unknown> {
	try {
		const parsed = JSON.parse(new TextDecoder().decode(base64UrlToBytes(segment, label)))
		if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
			throw new AuthSessionError('malformed', `JWT ${label} must be a JSON object`)
		}
		return parsed as Record<string, unknown>
	} catch (error) {
		if (error instanceof AuthSessionError) throw error
		throw new AuthSessionError('malformed', `invalid JSON in JWT ${label}`)
	}
}

function derToRawP1363(signature: Uint8Array): Uint8Array {
	if (signature.length === 64) return signature
	if (signature[0] !== 0x30) {
		throw new AuthSessionError('malformed', 'invalid ECDSA signature encoding')
	}
	let offset = 2
	if (signature[1] !== undefined && (signature[1] & 0x80) !== 0) {
		offset = 2 + (signature[1] & 0x7f)
	}
	if (signature[offset] !== 0x02) {
		throw new AuthSessionError('malformed', 'invalid ECDSA R integer marker')
	}
	const rLen = signature[offset + 1] ?? 0
	const rStart = offset + 2
	const r = signature.subarray(rStart, rStart + rLen)
	const sTagOffset = rStart + rLen
	if (signature[sTagOffset] !== 0x02) {
		throw new AuthSessionError('malformed', 'invalid ECDSA S integer marker')
	}
	const sLen = signature[sTagOffset + 1] ?? 0
	const sStart = sTagOffset + 2
	const s = signature.subarray(sStart, sStart + sLen)
	const out = new Uint8Array(64)
	const copyCoord = (src: Uint8Array, destOffset: number) => {
		const stripped = src.length > 32 && src[0] === 0 ? src.subarray(src.length - 32) : src
		if (stripped.length > 32) {
			throw new AuthSessionError('malformed', 'invalid ECDSA coordinate length')
		}
		out.set(stripped, destOffset + (32 - stripped.length))
	}
	copyCoord(r, 0)
	copyCoord(s, 32)
	return out
}

async function verifySignatureWithJwk(
	jwk: AuthJwk,
	alg: string,
	signingInput: Uint8Array,
	signature: Uint8Array,
): Promise<boolean> {
	const inputCopy = new Uint8Array(signingInput.byteLength)
	inputCopy.set(signingInput)
	try {
		if (alg === 'EdDSA') {
			if (jwk.kty !== 'OKP' || jwk.crv !== 'Ed25519' || !jwk.x) return false
			const key = await crypto.subtle.importKey(
				'jwk',
				{ kty: 'OKP', crv: 'Ed25519', x: jwk.x },
				'Ed25519',
				false,
				['verify'],
			)
			const sigCopy = new Uint8Array(signature.byteLength)
			sigCopy.set(signature)
			return await crypto.subtle.verify('Ed25519', key, sigCopy, inputCopy)
		}
		if (alg === 'ES256') {
			if (jwk.kty !== 'EC' || jwk.crv !== 'P-256' || !jwk.x || !jwk.y) return false
			const raw = derToRawP1363(signature)
			const sigCopy = new Uint8Array(raw.byteLength)
			sigCopy.set(raw)
			const key = await crypto.subtle.importKey(
				'jwk',
				{ kty: 'EC', crv: 'P-256', x: jwk.x, y: jwk.y },
				{ name: 'ECDSA', namedCurve: 'P-256' },
				false,
				['verify'],
			)
			return await crypto.subtle.verify({ name: 'ECDSA', hash: 'SHA-256' }, key, sigCopy, inputCopy)
		}
		return false
	} catch (error) {
		if (error instanceof AuthSessionError) throw error
		return false
	}
}

async function fetchJwks(url: string, doFetch: typeof fetch, force = false): Promise<AuthJwks> {
	const nowMs = Date.now()
	const cached = jwksCache.get(url)
	if (cached && !force && nowMs - cached.fetchedAt < KEY_CACHE_TTL_MS) {
		return cached.keys
	}
	if (cached && force && nowMs - cached.fetchedAt < UNKNOWN_KID_REFETCH_COOLDOWN_MS) {
		return cached.keys
	}
	const response = await doFetch(url, { headers: { accept: 'application/json' } })
	if (!response.ok) {
		throw new AuthSessionError('keys', `failed to fetch JWKS (${response.status})`, 503)
	}
	const payload = (await response.json()) as Partial<AuthJwks>
	if (!payload || !Array.isArray(payload.keys)) {
		throw new AuthSessionError('keys', 'invalid JWKS response payload', 503)
	}
	const jwks: AuthJwks = { keys: payload.keys }
	jwksCache.set(url, { keys: jwks, fetchedAt: nowMs })
	return jwks
}

function validateClaims(claims: Record<string, unknown>, options: VerifySessionOptions): void {
	const now = options.now ? options.now() : Math.floor(Date.now() / 1000)
	const leeway = options.leewaySeconds ?? 60
	if (claims.iss !== options.issuer) {
		throw new AuthSessionError('issuer', 'token issuer does not match expected issuer')
	}
	const allowedAudiences = Array.isArray(options.audience) ? options.audience : [options.audience]
	if (allowedAudiences.length === 0) {
		throw new AuthSessionError('audience', 'expected audience cannot be empty')
	}
	const tokenAud = claims.aud
	const matchesAud = Array.isArray(tokenAud)
		? tokenAud.some((item) => typeof item === 'string' && allowedAudiences.includes(item))
		: typeof tokenAud === 'string' && allowedAudiences.includes(tokenAud)
	if (!matchesAud) {
		throw new AuthSessionError('audience', 'token audience is not accepted')
	}
	if (typeof claims.exp !== 'number' || !Number.isFinite(claims.exp)) {
		throw new AuthSessionError('expired', 'token is missing numeric exp claim')
	}
	if (now - leeway >= claims.exp) {
		throw new AuthSessionError('expired', 'session token has expired')
	}
	if (typeof claims.nbf === 'number' && now + leeway < claims.nbf) {
		throw new AuthSessionError('expired', 'session token is not active yet')
	}
	if (typeof claims.iat === 'number' && now + leeway < claims.iat) {
		throw new AuthSessionError('expired', 'session token issued in the future')
	}
}

/** Verifies an EdDSA or ES256 Sylphx session JWT using static JWKS or a cached JWKS endpoint. */
export async function verifySessionToken(
	token: string,
	options: VerifySessionOptions,
): Promise<VerifiedAuthSession> {
	const parts = token.trim().split('.')
	if (parts.length !== 3 || !parts[0] || !parts[1] || !parts[2]) {
		throw new AuthSessionError('malformed', 'JWT must have three non-empty segments')
	}
	const [headerPart, payloadPart, sigPart] = parts as [string, string, string]
	const header = decodeJwtPart(headerPart, 'header')
	const alg = typeof header.alg === 'string' ? header.alg : ''
	if (alg !== 'EdDSA' && alg !== 'ES256') {
		throw new AuthSessionError('algorithm', `unsupported JWT algorithm "${alg}"`)
	}
	if (options.typ !== undefined && header.typ !== options.typ) {
		throw new AuthSessionError('malformed', 'unexpected JWT typ header')
	}
	const kid = typeof header.kid === 'string' ? header.kid : ''
	const jwksUrl = options.jwksUrl ?? `${options.issuer.replace(/\/+$/, '')}/v1/oauth/jwks.json`
	const doFetch = options.fetch ?? fetch

	let keySet = options.jwks ?? (await fetchJwks(jwksUrl, doFetch, false))
	let candidates = keySet.keys.filter((k) => !kid || k.kid === kid)
	if (candidates.length === 0 && !options.jwks) {
		keySet = await fetchJwks(jwksUrl, doFetch, true)
		candidates = keySet.keys.filter((k) => !kid || k.kid === kid)
	}
	if (candidates.length === 0) {
		throw new AuthSessionError('unknown_key', `no matching JWK for kid "${kid}"`)
	}

	const signingInput = new TextEncoder().encode(`${headerPart}.${payloadPart}`)
	const signature = base64UrlToBytes(sigPart, 'signature')
	let verified = false
	for (const key of candidates) {
		if (await verifySignatureWithJwk(key, alg, signingInput, signature)) {
			verified = true
			break
		}
	}
	if (!verified) {
		throw new AuthSessionError('signature', 'invalid JWT signature')
	}

	const claims = decodeJwtPart(payloadPart, 'payload')
	validateClaims(claims, options)

	const userId = typeof claims.sub === 'string' ? claims.sub : ''
	if (!userId) {
		throw new AuthSessionError('malformed', 'verified token missing subject (`sub`) claim')
	}
	return {
		authenticated: true,
		userId,
		sessionId:
			typeof claims.sid === 'string'
				? claims.sid
				: typeof claims.jti === 'string'
					? claims.jti
					: undefined,
		orgId: typeof claims.org_id === 'string' ? claims.org_id : undefined,
		orgRole: typeof claims.org_role === 'string' ? claims.org_role : undefined,
		orgSlug: typeof claims.org_slug === 'string' ? claims.org_slug : undefined,
		email: typeof claims.email === 'string' ? claims.email : undefined,
		name: typeof claims.name === 'string' ? claims.name : undefined,
		token: token.trim(),
		expiresAt: typeof claims.exp === 'number' ? claims.exp : undefined,
		claims,
	}
}

function unwrapRequest(source: AuthRequestSource): Request {
	return source instanceof Request ? source : source.request
}

function parseCookieHeader(cookieHeader: string | null): Map<string, string> {
	const map = new Map<string, string>()
	if (!cookieHeader) return map
	for (const segment of cookieHeader.split(';')) {
		const eq = segment.indexOf('=')
		if (eq <= 0) continue
		const name = segment.slice(0, eq).trim()
		const rawVal = segment.slice(eq + 1).trim()
		if (!name) continue
		try {
			map.set(name, decodeURIComponent(rawVal))
		} catch {
			map.set(name, rawVal)
		}
	}
	return map
}

/** Extracts a bearer token (`Authorization: Bearer ...`) or session cookie from a Web Request / SolidStart FetchEvent. */
export function extractSessionToken(
	eventOrRequest: AuthRequestSource,
	cookieName?: string,
): string | null {
	const req = unwrapRequest(eventOrRequest)
	const authHeader = req.headers.get('authorization')
	if (authHeader) {
		const match = /^Bearer\s+(.+)$/i.exec(authHeader.trim())
		if (match?.[1]) return match[1].trim()
	}
	const cookies = parseCookieHeader(req.headers.get('cookie'))
	const candidates = cookieName ? [cookieName, ...DEFAULT_COOKIE_NAMES] : DEFAULT_COOKIE_NAMES
	for (const name of candidates) {
		const value = cookies.get(name)
		if (value) return value
	}
	return null
}

/** Returns the verified session for a Request/FetchEvent, or `null` when missing or invalid. */
export async function getAuthSession(
	eventOrRequest: AuthRequestSource,
	options: RequireAuthOptions,
): Promise<VerifiedAuthSession | null> {
	const token = extractSessionToken(eventOrRequest, options.cookieName)
	if (!token) return null
	try {
		return await verifySessionToken(token, options)
	} catch {
		return null
	}
}

/**
 * SolidStart / server route guard (`requireAuth(event, options)`):
 * - Verifies `Authorization: Bearer` or `__Host-session` / custom cookie token.
 * - Throws `Response` `302` redirect to `redirectTo` if `redirectTo` is set, otherwise throws `AuthSessionError`.
 */
export async function requireAuth(
	eventOrRequest: AuthRequestSource,
	options: RequireAuthOptions,
): Promise<VerifiedAuthSession> {
	const req = unwrapRequest(eventOrRequest)
	const token = extractSessionToken(req, options.cookieName)
	const reject = (error: AuthSessionError): never => {
		if (options.redirectTo) {
			const param = options.returnToParam ?? 'return_to'
			let destination = options.redirectTo
			try {
				const reqUrl = new URL(req.url)
				const nextPath = `${reqUrl.pathname}${reqUrl.search}`
				const sep = destination.includes('?') ? '&' : '?'
				destination = `${destination}${sep}${encodeURIComponent(param)}=${encodeURIComponent(nextPath)}`
			} catch {
				// Ignore malformed request URL; redirect cleanly to configured location.
			}
			throw new Response(null, {
				status: 302,
				headers: { location: destination },
			})
		}
		throw error
	}

	if (!token) {
		return reject(new AuthSessionError('missing_token', 'authentication required'))
	}
	try {
		return await verifySessionToken(token, options)
	} catch (error) {
		if (error instanceof AuthSessionError) {
			return reject(error)
		}
		return reject(new AuthSessionError('unauthorized', 'invalid session token'))
	}
}
