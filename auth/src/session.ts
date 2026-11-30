import { type AuthCookie, type AuthFetch, pkceChallenge, random, token, transport } from './http.js'
import { authResponse, SignInFailure } from './sign-in-diagnostics.js'

/** Exchange a verified Identity session via the canonical Management OAuth bridge. */
export async function exchangeManagementSession(options: {
	request: Request
	apiOrigin: string
	clientId: string
	redirectUri: string
	session: string
	/** Use the verified user’s browser organization preference on Management. */
	browserSession?: boolean
	sessionCookie: string
	refreshCookie: string
	fetch?: AuthFetch
}): Promise<AuthCookie[]> {
	const { request, apiOrigin, clientId, redirectUri, session, sessionCookie, refreshCookie } =
		options
	const identity = transport(request, options.fetch ?? ((url, init) => fetch(url, init)), apiOrigin)
	const verifier = random()
	const state = random()
	const { data: grant, status: authorizeStatus } = await authResponse('oauth_authorize', async () =>
		identity('/v1/oauth/authorize', {
			bearer: session,
			body: {
				client_id: clientId,
				redirect_uri: redirectUri,
				response_type: 'code',
				scope: 'openid profile email',
				state,
				nonce: random(),
				code_challenge: await pkceChallenge(verifier),
				code_challenge_method: 'S256',
			},
		}),
	)
	if (grant.state !== state)
		throw new SignInFailure('oauth_authorize', 'state_mismatch', authorizeStatus)
	if (grant.consent_required === true)
		throw new SignInFailure('oauth_authorize', 'consent_required', authorizeStatus)
	if (grant.consent_required !== false || !token(grant.code))
		throw new SignInFailure('oauth_authorize', 'invalid_response', authorizeStatus)
	const code = grant.code
	const { data: proof, status: tokenStatus } = await authResponse('oauth_token', () =>
		identity('/v1/oauth/token', {
			body: new URLSearchParams({
				grant_type: 'authorization_code',
				client_id: clientId,
				redirect_uri: redirectUri,
				code,
				code_verifier: verifier,
			}),
		}),
	)
	if (proof.token_type !== 'Bearer' || !token(proof.access_token))
		throw new SignInFailure('oauth_token', 'invalid_response', tokenStatus)
	const identityProof = proof.access_token
	const { data, status: managementStatus } = await authResponse('identity_exchange', () =>
		identity('/v1/auth/identity-exchange', {
			body: {
				identity_access_token: identityProof,
				client_id: clientId,
				...(options.browserSession && { browser_session: true }),
			},
		}),
	)
	const {
		access_token: access,
		refresh_token: refresh,
		expires_in: accessAge,
		refresh_expires_at: expiry,
	} = data
	const refreshAge =
		typeof expiry === 'string' ? Math.floor((Date.parse(expiry) - Date.now()) / 1000) : NaN
	if (
		data.token_type !== 'Bearer' ||
		!token(access) ||
		!token(refresh) ||
		typeof accessAge !== 'number' ||
		!Number.isSafeInteger(accessAge) ||
		accessAge < 1 ||
		!Number.isFinite(refreshAge) ||
		refreshAge < 1
	)
		throw new SignInFailure('identity_exchange', 'invalid_response', managementStatus)
	return [
		[sessionCookie, access, Math.min(3600, accessAge)],
		[refreshCookie, refresh, Math.min(30 * 86400, refreshAge)],
	]
}
