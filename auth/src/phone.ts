import { refused } from './email.js'
import { type Data, field, type Identity, json, problem, RANDOM, reply } from './http.js'

type Scope = { query?: Record<string, string>; bearer?: string }

/** No account data or credentials leave this bridge in a JSON response. */
export async function phoneEntry(
	identity: Identity,
	input: Data,
	ctx: {
		scope: Scope
		mode: 'server' | 'browser'
		complete(data: Data): Promise<Response>
	},
) {
	if (input.action === 'start') {
		const phone = field(input, 'phone', 16)
		const captcha = field(input, 'captchaToken', 4096)
		if (
			!phone ||
			!/^\+[1-9][0-9]{7,14}$/.test(phone) ||
			(input.captchaToken !== undefined && !captcha)
		)
			return problem('invalid_input', 400)
		const res = await identity('/v1/client/sign-in/phone', {
			...ctx.scope,
			body: { phone, session_mode: ctx.mode, ...(captcha && { captcha_token: captcha }) },
		})
		const data = await json(res)
		if (!res.ok) return refused(res, 'invalid_input')
		return data.step === 'sms_otp' && typeof data.flow === 'string' && RANDOM.test(data.flow)
			? reply({ step: 'sms_otp', flow: data.flow })
			: problem('unavailable', 502)
	}
	if (input.action !== 'verify') return problem('not_found', 404)
	const flow = field(input, 'flow', 43)
	const code = field(input, 'code', 6)
	if (!flow || !RANDOM.test(flow) || !code || !/^[0-9]{6}$/.test(code))
		return problem('invalid_code', 400)
	const body: Data = { flow, code }
	if (input.factor !== undefined || input.method !== undefined) {
		const factor = field(input, 'factor', 128)
		if (!factor || (input.method !== 'totp' && input.method !== 'recovery_code'))
			return problem('invalid_code', 400)
		body.factor_proofs = [{ factor_type: input.method, factor_id: '', response: factor }]
	}
	const res = await identity('/v1/client/sign-in/phone/verify', { ...ctx.scope, body })
	const data = await json(res)
	if (res.status === 401 && data.code === 'mfa_required' && input.factor === undefined)
		return reply({ step: 'mfa' })
	if (!res.ok) return refused(res, 'invalid_code')
	return ctx.complete(data)
}
