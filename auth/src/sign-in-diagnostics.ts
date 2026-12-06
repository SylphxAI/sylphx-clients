import { isProvider, type Provider } from './client.js'
import { type Data, json, obj } from './http.js'

type Step =
	| 'oauth_callback'
	| 'ticket_redeem'
	| 'oauth_authorize'
	| 'oauth_token'
	| 'identity_exchange'
	| 'email_bridge'
	| 'phone_bridge'

// Closed vocabulary. Never record upstream descriptions, exception messages,
// URLs, request headers, or payloads; even a field named "code" can be a secret.
const outcomes = [
	'access_denied',
	'account_exists',
	'auth_store_unavailable',
	'consent_required',
	'expired',
	'flow_missing',
	'flow_mismatch',
	'instance_mismatch',
	'invalid_client',
	'invalid_grant',
	'invalid_request',
	'invalid_response',
	'invalid_scope',
	'invalid_ticket',
	'invalid_token',
	'identity_email_unverified',
	'identity_exchange_unavailable',
	'identity_no_org',
	'identity_org_ambiguous',
	'identity_org_unknown',
	'identity_token_required',
	'identity_unauthorized',
	'legal_consent_required',
	'login_required',
	'provider_error',
	'provider_unavailable',
	'request_failed',
	'server_error',
	'session_unavailable',
	'sign_in_failed',
	'state_mismatch',
	'temporarily_unavailable',
	'unauthorized',
	'unauthorized_client',
	'unavailable',
	'unverified_email',
	'upstream_auth_error',
	'upstream_refused',
] as const
const known = new Set<unknown>(outcomes)
type Outcome = (typeof outcomes)[number]

export class SignInFailure extends Error {
	constructor(
		readonly step: Step,
		readonly outcome: Outcome,
		readonly status: number | null,
	) {
		super(outcome)
	}
}

export function reportSignInFailure(failure: SignInFailure, provider?: Provider) {
	console.warn(
		JSON.stringify({
			step: failure.step,
			provider: isProvider(provider) ? provider : null,
			http_status: failure.status,
			error_code: failure.outcome,
		}),
	)
}

export function authOutcome(value: unknown, fallback: Outcome): Outcome {
	return known.has(value) ? (value as Outcome) : fallback
}

export async function authResponse(step: Step, send: () => Promise<Response>) {
	let response: Response
	try {
		response = await send()
	} catch {
		throw new SignInFailure(step, 'request_failed', null)
	}
	let data: Data
	try {
		data = await json(response)
	} catch {
		throw new SignInFailure(
			step,
			response.ok ? 'invalid_response' : 'upstream_refused',
			response.status,
		)
	}
	if (!response.ok) {
		const code = data.code ?? obj(data.error).code ?? data.error
		throw new SignInFailure(step, authOutcome(code, 'upstream_refused'), response.status)
	}
	return { status: response.status, data }
}
