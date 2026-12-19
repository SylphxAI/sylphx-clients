/**
 * SolidStart / Web-standard server & SSR authentication helpers for `@sylphx/auth-solid`.
 *
 * Delegates JWT/JWKS WebCrypto verification to `@sylphx/auth/verify` (Single Source of Truth)
 * with zero `node:*` imports so `@sylphx/auth-solid` bundles cleanly across browsers, SSR,
 * Cloudflare Workers, Bun, and Node.
 */

import {
	AuthSessionError,
	type VerifiedAuthSession,
	type VerifySessionOptions,
	verifySessionToken,
} from '@sylphx/auth/verify'

export {
	type AuthJwk,
	type AuthJwks,
	AuthSessionError,
	type AuthVerifyErrorCode,
	type VerifiedAuthSession,
	type VerifySessionOptions,
	verifySessionToken,
} from '@sylphx/auth/verify'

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
