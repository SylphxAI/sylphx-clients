import {
	type AuthMethod,
	authRoutePrefix,
	type EntryConfig as BaseEntryConfig,
	type Provider,
	providerDestination,
	providers,
	safeReturnTo,
} from '@sylphx/auth/client'
import { createEffect, createSignal, onCleanup, onMount } from 'solid-js'

import { catalogs } from './messages.js'
import { isErrorCode, postAuthJSON, SignInError, type SignInErrorCode } from './sign-in-request.js'
import { decodeBase64Url, encodeBase64Url } from './sign-in-webauthn.js'

const errors = catalogs.en.errors

export { type SignInErrorCode, unavailable } from './sign-in-request.js'

type EntryConfig = BaseEntryConfig & { smsOtp?: boolean }

export type SignInStep =
	| 'choose'
	| 'password'
	| 'signup'
	| 'check_email'
	| 'confirm'
	| 'otp'
	| 'phone'
	| 'mfa'
	| 'recover'
	| 'recovery_sent'
type RequestResult = {
	authorize?: string
	next?: string
	step?: 'check_email' | 'mfa' | 'recovery_sent' | 'sms_otp'
	flow?: string
	challenge?: string
	challengeId?: string
	rpId?: string
	credentials?: string[]
}

export type SignInControllerOptions = {
	/** A path already allowlisted by the application. */
	next: string
	/** The login URL's query string, read once at construction. */
	search: string
	/** The same-origin login pathname, used to scrub a confirmation link. */
	loginPath?: string
	/** Public methods loaded by the host on the server, reused on hydration. */
	initialConfig?: EntryConfig
	/** Same-origin pathname, defaults to /auth. */
	routePrefix?: string
	/** Start a discoverable WebAuthn request once on the sign-in screen. */
	conditionalPasskey?: boolean
	/** Ask the host for a fresh CAPTCHA proof for each SMS send when required by Auth. */
	getSmsCaptchaToken?: () => Promise<string | undefined>
	/** Return only versions the user has accepted; undefined means no acceptance. */
	getAcceptance?: () => Readonly<Record<string, string>> | undefined
	/** Require the host to explicitly grant agreement before any authentication request. */
	requireAgreement?: boolean
	/** The host's current agreement state. Pass a reactive prop or getter. */
	agreementAccepted?: boolean
	/** Invoked with the validated provider destination before leaving the page. */
	beforeOAuthNavigate?: (provider: Provider, target: string) => void | Promise<void>
}

/** Create under a Solid owner. Requests start on mount and abort on cleanup. */
export function createSignInController(options: SignInControllerOptions) {
	const search = new URLSearchParams(options.search)
	const next = safeReturnTo(options.next)
	const route = authRoutePrefix(options.routePrefix)
	const loginPath = safeReturnTo(options.loginPath, '/login').split(/[?#]/, 1)[0]
	const challengeId = search.get('challenge_id')
	const verification = search.get('token')
	const hasVerification =
		!!challengeId && !!verification && search.get('type') === 'email_verification'
	const [config, setConfig] = createSignal<EntryConfig | undefined>(options.initialConfig)
	const [configFailed, setConfigFailed] = createSignal(false)
	const [step, setStep] = createSignal<SignInStep>('choose')
	const [email, setEmail] = createSignal('')
	const [phone, setPhone] = createSignal('')
	const [sms, setSms] = createSignal(false)
	const initialError = search.get('error')
	const [errorCode, setErrorCode] = createSignal<SignInErrorCode | ''>(
		isErrorCode(initialError) ? initialError : '',
	)
	const error = () => {
		const value = errorCode()
		return value ? errors[value] : ''
	}
	const [busy, setBusy] = createSignal('')
	const agreementAllowed = () => !options.requireAgreement || options.agreementAccepted === true
	const [showPassword, setShowPassword] = createSignal(false)
	const [canPasskey, setCanPasskey] = createSignal(false)
	const [conditionalReady, setConditionalReady] = createSignal(false)
	let conditional: AbortController | undefined
	let attemptedConditional = false
	const [code, setCode] = createSignal('')
	const [flow, setFlow] = createSignal('')
	const [challenge, setChallenge] = createSignal('')
	const [confirmAfterMfa, setConfirmAfterMfa] = createSignal(false)
	const [recovery, setRecovery] = createSignal(false)
	const [resendAt, setResendAt] = createSignal(0)
	const [now, setNow] = createSignal(0)
	const wait = () => Math.max(0, Math.ceil((resendAt() - now()) / 1000))
	let confController: AbortController | undefined
	const controller = new AbortController()

	async function loadConfig() {
		if (controller.signal.aborted) return
		setConfigFailed(false)
		setConfig(undefined)
		confController?.abort()
		const attempt = new AbortController()
		confController = attempt
		try {
			const res = await fetch(`${route}/config`, {
				referrerPolicy: 'origin',
				redirect: 'error',
				signal: AbortSignal.any([attempt.signal, AbortSignal.timeout(12_000)]),
			})
			if (!res.ok) throw new Error()
			const data = (await res.json()) as EntryConfig
			if (
				!data ||
				!Array.isArray(data.providers) ||
				!data.providers.every((id) => typeof id === 'string' && Object.hasOwn(providers, id)) ||
				[data.password, data.signup, data.otp, data.passkey].some(
					(value) => typeof value !== 'boolean',
				) ||
				[data.recovery, data.passkeyEnrollment, data.smsOtp].some(
					(value) => value !== undefined && typeof value !== 'boolean',
				)
			)
				throw new Error()
			if (!attempt.signal.aborted) setConfig(data)
		} catch {
			if (!attempt.signal.aborted && !controller.signal.aborted) setConfigFailed(true)
		}
	}
	onMount(() => {
		setCanPasskey(window.isSecureContext && typeof PublicKeyCredential !== 'undefined')
		if (hasVerification) {
			setStep('confirm')
			// Keep the mail proof only in memory, never in an outbound URL.
			window.history.replaceState(
				window.history.state,
				'',
				`${loginPath}?${new URLSearchParams({ next })}`,
			)
		}
		if (!config()) void loadConfig()
		if (options.conditionalPasskey && canPasskey()) {
			void PublicKeyCredential.isConditionalMediationAvailable?.()
				.then((supported) => {
					if (!controller.signal.aborted) setConditionalReady(supported)
				})
				.catch(() => undefined)
		}
		const timer = window.setInterval(() => setNow(Date.now()), 1000)
		onCleanup(() => {
			window.clearInterval(timer)
			confController?.abort()
			stopConditional()
			controller.abort()
		})
	})

	function stopConditional() {
		conditional?.abort()
		conditional = undefined
	}

	function go(to: SignInStep) {
		if (to !== 'choose') stopConditional()
		if (to === 'choose' || to === 'phone') {
			setFlow('')
			setCode('')
			setChallenge('')
			setSms(false)
		}
		if (to === 'choose') setPhone('')
		setErrorCode('')
		setShowPassword(false)
		setStep(to)
	}
	async function post(
		path: string,
		body: Record<string, unknown>,
		signal = controller.signal,
	): Promise<RequestResult> {
		if (!agreementAllowed()) throw new SignInError('acceptance_required')
		return (await postAuthJSON(
			path,
			{ ...body, acceptance: options.getAcceptance?.() },
			AbortSignal.any([controller.signal, signal]),
		)) as RequestResult
	}
	async function request(action: string, fields: Record<string, unknown> = {}, channel = 'email') {
		const data = await post(`${route}/${channel}`, { action, next, ...fields })
		if (!controller.signal.aborted && typeof data.next === 'string')
			window.location.assign(safeReturnTo(data.next, next))
		return data
	}
	async function run(label: string, op: () => Promise<void>) {
		if (busy() || controller.signal.aborted) return
		if (!agreementAllowed()) {
			setErrorCode('acceptance_required')
			return
		}
		attemptedConditional = true
		stopConditional()
		setBusy(label)
		setErrorCode('')
		try {
			await op()
		} catch (cause) {
			if (!controller.signal.aborted)
				setErrorCode(cause instanceof SignInError ? cause.code : 'unavailable')
		} finally {
			setBusy('')
		}
	}
	function social(provider: Provider) {
		if (!config()?.providers.includes(provider)) return
		return run(providers[provider][0], async () => {
			const { authorize } = await post(`${route}/start/${provider}`, { next })
			const target = providerDestination(provider, authorize)
			if (!target) throw new Error()
			if (controller.signal.aborted) return
			if (!agreementAllowed()) throw new SignInError('acceptance_required')
			await options.beforeOAuthNavigate?.(provider, target)
			if (!agreementAllowed()) throw new SignInError('acceptance_required')
			if (!controller.signal.aborted) window.location.assign(target)
		})
	}
	const canRecover = () => config()?.password === true && config()?.recovery === true
	function sendRecovery() {
		if (!canRecover() || step() !== 'recover') return
		return run('recovery', async () => {
			const data = await post(`${route}/email`, {
				action: 'recovery_start',
				email: email().trim(),
				next,
			})
			if (data.step !== 'recovery_sent') throw new Error()
			if (!controller.signal.aborted) go('recovery_sent')
		})
	}
	function sendCode(useSms = false) {
		if (useSms ? config()?.smsOtp !== true || !['phone', 'otp'].includes(step()) : !config()?.otp)
			return
		if (step() === 'otp' && wait() > 0) return
		return run(useSms ? 'phone' : 'email', async () => {
			const data = useSms
				? await request(
						'start',
						{ phone: phone(), captchaToken: await options.getSmsCaptchaToken?.() },
						'phone',
					)
				: await request('otp_start', { email: email().trim() })
			if (typeof data.flow !== 'string' || !data.flow || (useSms && data.step !== 'sms_otp'))
				throw new Error()
			setFlow(data.flow)
			setCode('')
			setSms(useSms)
			const sentAt = Date.now()
			setNow(sentAt)
			setResendAt(sentAt + 30_000)
			go('otp')
		})
	}
	function verifyOtp(fields: Record<string, unknown>) {
		return sms() ? request('verify', fields, 'phone') : request('otp_verify', fields)
	}
	function verifyCode(value = code()) {
		if (step() !== 'otp' || busy() || !/^\d{6}$/.test(value)) return
		setCode(value)
		return run('verify', async () => {
			const data = await verifyOtp({ flow: flow(), code: value })
			if (data.step === 'mfa') {
				setChallenge('')
				setRecovery(false)
				go('mfa')
			}
		})
	}
	async function getPasskey(signal: AbortSignal, autofill: boolean) {
		const { challenge, challengeId, rpId, credentials } = await post(
			`${route}/email`,
			{ action: 'passkey_start', next },
			signal,
		)
		if (signal.aborted || !challenge || !challengeId || !rpId || !credentials) return
		if (!agreementAllowed()) throw new SignInError('acceptance_required')
		// Conditional mediation is for discoverable credentials only. Do not
		// silently discard an upstream credential restriction.
		if (autofill && credentials.length) return
		const assertion = await navigator.credentials.get({
			signal,
			...(autofill && { mediation: 'conditional' as const }),
			publicKey: {
				challenge: decodeBase64Url(challenge),
				rpId,
				...(autofill ? {} : { timeout: 60_000 }),
				userVerification: 'required',
				allowCredentials: credentials.map((id) => ({
					id: decodeBase64Url(id),
					type: 'public-key',
				})),
			},
		})
		if (
			signal.aborted ||
			!(assertion instanceof PublicKeyCredential) ||
			!(assertion.response instanceof AuthenticatorAssertionResponse)
		)
			return
		const response = assertion.response
		return {
			challenge_id: challengeId,
			credential_id: encodeBase64Url(assertion.rawId),
			client_data_json: encodeBase64Url(response.clientDataJSON),
			authenticator_data: encodeBase64Url(response.authenticatorData),
			signature: encodeBase64Url(response.signature),
			user_handle: response.userHandle ? encodeBase64Url(response.userHandle) : '',
		}
	}

	function passkey() {
		if (
			!canPasskey() ||
			!config()?.passkey ||
			(step() !== 'choose' && !(step() === 'confirm' && hasVerification))
		)
			return
		// This is a separate sign-in, not a submission of the email proof.
		return run('passkey', async () => {
			const fields = await getPasskey(controller.signal, false).catch((error: unknown) => {
				if (error instanceof DOMException && error.name === 'NotAllowedError') return
				throw error
			})
			if (!fields) throw new SignInError('method_unavailable')
			await request('passkey_verify', fields)
		})
	}

	createEffect(() => {
		if (!agreementAllowed()) {
			stopConditional()
			return
		}
		if (attemptedConditional || !conditionalReady() || step() !== 'choose' || !config()?.passkey)
			return
		// If the host requires an explicit gesture, wait until its reactive consent accessor permits it.
		if (options.getAcceptance && !options.getAcceptance()) return
		attemptedConditional = true
		const attempt = new AbortController()
		conditional = attempt
		void getPasskey(attempt.signal, true)
			.then((fields) => {
				if (fields && !attempt.signal.aborted && !controller.signal.aborted) {
					return run('passkey', async () => {
						await request('passkey_verify', fields)
					})
				}
				return undefined
			})
			.catch(() => undefined)
			.finally(() => {
				if (conditional === attempt) conditional = undefined
			})
	})

	function continueWithEmail(method?: Extract<AuthMethod, 'otp' | 'password'>) {
		if (method !== 'password' && config()?.otp) return sendCode()
		if (method === 'otp') return undefined
		if (config()?.password && !busy()) go('password')
		return undefined
	}
	function submitPassword(password: string) {
		const mode = step()
		if (mode !== 'password' && mode !== 'signup' && mode !== 'confirm') return
		if (mode === 'confirm' && !hasVerification) return
		return run('password', async () => {
			const data = await request(mode === 'confirm' ? 'verify_signup' : mode, {
				email: email().trim(),
				password,
				...(mode === 'confirm' ? { challengeId, verification } : {}),
			})
			if (data.step === 'check_email') go('check_email')
			if (data.step === 'mfa' && data.challenge) {
				setChallenge(data.challenge)
				setConfirmAfterMfa(mode === 'confirm')
				setRecovery(false)
				go('mfa')
			}
		})
	}
	function submitMfa(value: string) {
		if (step() !== 'mfa') return
		const factor = value.trim()
		const method = recovery() ? 'recovery_code' : 'totp'
		return run('verify', async () => {
			if (challenge())
				await request('mfa', {
					challenge: challenge(),
					code: factor,
					method,
					...(confirmAfterMfa() ? { challengeId, verification } : {}),
				})
			else await verifyOtp({ flow: flow(), code: code(), factor, method })
		})
	}

	return {
		emailRoute: `${route}/email`,
		phoneRoute: `${route}/phone`,
		phone,
		setPhone,
		sms,
		config,
		configFailed,
		loadConfig,
		step,
		go,
		email,
		setEmail,
		error,
		errorCode,
		agreementAllowed,
		busy,
		showPassword,
		setShowPassword,
		canPasskey,
		code,
		setCode,
		recovery,
		setRecovery,
		wait,
		continueWithEmail,
		social,
		sendCode,
		canRecover,
		sendRecovery,
		verifyCode,
		passkey,
		submitPassword,
		submitMfa,
	}
}
