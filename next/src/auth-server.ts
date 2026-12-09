import { createVerifier, type Jwks, verifyWithKeys } from '@sylphx/sdk/auth/verify'

export interface NextVerifyAuthOptions {
	issuer: string
	audience: string | string[]
	jwksUrl?: string
	publicKeys?: Jwks
	cookieName?: string
	leewaySeconds?: number
	signInUrl?: string
	fetch?: typeof fetch
	nowSeconds?: () => number
}

export interface NextAuthSession {
	readonly authenticated: true
	readonly userId: string
	readonly sessionId: string | undefined
	readonly orgId: string | undefined
	readonly orgRole: string | undefined
	readonly orgSlug: string | undefined
	readonly token: string
	readonly claims: Record<string, unknown>
}

const DEFAULT_COOKIE_NAMES = ['__Host-session', '__Host-auth_session', 'sylphx_session', 'session']

export function extractBearerOrCookieToken(
	headerMap: { get(name: string): string | null },
	cookieMap: { get(name: string): { value: string } | undefined },
	explicitCookieName?: string,
): string | null {
	const authHeader = headerMap.get('authorization')
	if (authHeader) {
		const match = /^Bearer\s+(.+)$/i.exec(authHeader.trim())
		if (match?.[1]) return match[1].trim()
	}
	const candidates = explicitCookieName
		? [explicitCookieName, ...DEFAULT_COOKIE_NAMES]
		: DEFAULT_COOKIE_NAMES
	for (const name of candidates) {
		const value = cookieMap.get(name)?.value
		if (value) return value
	}
	return null
}

export async function verifyNextSessionToken(
	token: string,
	options: NextVerifyAuthOptions,
): Promise<NextAuthSession> {
	let claims: Record<string, unknown>
	if (options.publicKeys) {
		const now = options.nowSeconds ? options.nowSeconds() : Math.floor(Date.now() / 1000)
		claims = (await verifyWithKeys(
			token,
			options.publicKeys,
			{
				issuer: options.issuer,
				audience: options.audience,
				leewaySeconds: options.leewaySeconds,
			},
			now,
		)) as Record<string, unknown>
	} else {
		const verify = createVerifier({
			issuer: options.issuer,
			audience: options.audience,
			jwksUrl: options.jwksUrl,
			leewaySeconds: options.leewaySeconds,
			fetch: options.fetch,
		})
		claims = (await verify(token)) as Record<string, unknown>
	}
	const userId = typeof claims.sub === 'string' ? claims.sub : ''
	if (!userId) throw new Error('@sylphx/next/auth: verified token has no `sub` claim')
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
		token,
		claims,
	}
}
