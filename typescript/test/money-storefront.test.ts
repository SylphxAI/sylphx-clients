// Money public storefront catalog, client/guest/user checkout & portal doors,
// claim (both publishable-key client door & server secret-key door), redeem,
// and own-entitlement checks.

import { describe, expect, test } from 'bun:test'
import { createSylphx, type FetchLike, Sylphx } from '../src/index.js'

interface Sent {
	method: string
	url: URL
	headers: Record<string, string>
	body: unknown
}

function fake(replies: { status: number; body: unknown; headers?: Record<string, string> }[]) {
	const sent: Sent[] = []
	const impl: FetchLike = async (input, init) => {
		sent.push({
			method: init?.method ?? 'GET',
			url: new URL(String(input)),
			headers: (init?.headers ?? {}) as Record<string, string>,
			body: init?.body == null ? undefined : JSON.parse(String(init.body)),
		})
		const reply = replies.shift()
		if (reply === undefined) throw new Error('no reply queued')
		return new Response(JSON.stringify(reply.body), {
			status: reply.status,
			headers: { 'sylphx-request-id': `req_${reply.status}`, ...(reply.headers ?? {}) },
		})
	}
	return { sent, fetch: impl }
}

const ORG = 'org_storefront'
const PROJECT = 'prj_storefront'
const ENV = 'live'
const PK = 'sylphx_pk_live_storefront_fixture' // gitleaks:allow
const SK = 'sylphx_sk_live_storefront_fixture' // gitleaks:allow
const USER_JWT = 'eyJhbGciOiJFUzI1NiJ9.eyJzdWIiOiJ1c3JfMTIzIn0.sig' // gitleaks:allow

describe('Money storefront and client/user lifecycle SDK', () => {
	test('getCatalog calls the public regional catalog door with publishable key and ignores Auth origin overrides', async () => {
		const f = fake([
			{
				status: 200,
				body: {
					name: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/price_catalogs/default`,
					uid: 'cat_fs01abc',
					meta: { etag: 'W/"7"' },
					spec: {
						currency_mode: 'country_locked',
						fx_rates_per_usd: { GBP: '0.79', HKD: '7.80' },
						application_data: { banner: 'launch-sale', tiers: ['starter', 'pro'] },
						products: [
							{
								key: 'pro',
								display_name: 'Pro Plan',
								prices: [{ key: 'pro_monthly', unit_amounts: { USD: '1999', GBP: '1599' } }],
							},
						],
					},
					status: { observed_generation: '7' },
					products: [
						{
							key: 'pro',
							display_name: 'Pro Plan',
							prices: [{ key: 'pro_monthly', unit_amounts: { USD: '1999', GBP: '1599' } }],
						},
					],
				},
			},
		])
		const sx = new Sylphx({
			publishableKey: PK,
			baseUrl: 'https://staging.api.sylphx.test',
			origins: { 'https://api.sylphx.com': 'https://auth.custom.invalid' },
			fetch: f.fetch,
		})
		const catalog = await sx.money.storefront.getCatalog({ org: ORG, project: PROJECT, env: ENV })
		expect(catalog.name).toBe(`orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/price_catalogs/default`)
		expect(catalog.products?.[0]?.key).toBe('pro')
		expect(catalog.products?.[0]?.prices?.[0]?.unitAmounts?.GBP).toBe('1599')
		expect(catalog.spec?.currencyMode).toBe('country_locked')
		expect(catalog.spec?.fxRatesPerUsd?.HKD).toBe('7.80')
		expect(catalog.spec?.applicationData).toEqual({
			banner: 'launch-sale',
			tiers: ['starter', 'pro'],
		})
		expect(f.sent).toHaveLength(1)
		expect(f.sent[0]!.method).toBe('GET')
		expect(f.sent[0]!.url.toString()).toBe(
			`https://staging.api.sylphx.test/v1/money/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/catalog`,
		)
		expect(f.sent[0]!.headers.authorization).toBe(`Bearer ${PK}`)
		expect(f.sent[0]!.headers['x-sylphx-key']).toBeUndefined()
		expect(f.sent[0]!.headers['sylphx-effect-id']).toBeUndefined()
		expect(f.sent[0]!.headers['idempotency-key']).toBeUndefined()
	})

	test('createCheckout sends exact wire schema, CORS-safe idempotency-key without sylphx-effect-id, and retries safely', async () => {
		const f = fake([
			{
				status: 503,
				body: { code: 'UNAVAILABLE', detail: 'retry', retryable: true },
				headers: { 'retry-after': '0' },
			},
			{
				status: 200,
				body: {
					name: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/chk_123`,
					url: 'https://checkout.stripe.test/c/pay/cs_test_guest_123',
					processor_session_id: 'cs_test_guest_123',
					guest: true,
					claimed: false,
					claim_secret: 'clm_browser_proof_123',
					claim_secret_expires_at: '2026-12-15T12:00:00Z',
				},
			},
		])
		const sx = new Sylphx({ publishableKey: PK, baseUrl: 'https://api.sylphx.com', fetch: f.fetch })
		const session = await sx.money.storefront.createCheckout({
			org: ORG,
			project: PROJECT,
			env: ENV,
			price: 'pro_monthly',
			quantity: 2,
			successUrl: 'https://store.example/return?session_id={CHECKOUT_SESSION_ID}',
			cancelUrl: 'https://store.example/pricing',
			currencyCode: 'GBP',
			locale: 'en-GB',
			allowPromotionCodes: true,
			buyerCountryCode: 'GB',
			consent: { termsAccepted: true, termsVersion: 'v2', termsText: 'I agree to the terms.' },
			taxIdCollection: { enabled: false },
			disableProcessorRecovery: true,
			metadata: { campaign: 'day1' },
		})
		expect(session.url).toBe('https://checkout.stripe.test/c/pay/cs_test_guest_123')
		expect(session.guest).toBe(true)
		expect(session.claimed).toBe(false)
		expect(session.claimSecret).toBe('clm_browser_proof_123')
		expect(f.sent).toHaveLength(2)
		expect(f.sent[0]!.url.pathname).toBe(
			`/v1/money/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions:clientCreate`,
		)
		const idemKey = f.sent[0]!.headers['idempotency-key']
		expect(idemKey).toBeDefined()
		expect(f.sent[1]!.headers['idempotency-key']).toBe(idemKey)
		expect(f.sent[0]!.headers['sylphx-effect-id']).toBeUndefined()
		expect(f.sent[0]!.headers['sylphx-version']).toBeUndefined()
		expect(f.sent[0]!.body).toEqual({
			price: 'pro_monthly',
			quantity: 2,
			success_url: 'https://store.example/return?session_id={CHECKOUT_SESSION_ID}',
			cancel_url: 'https://store.example/pricing',
			currency_code: 'GBP',
			locale: 'en-GB',
			allow_promotion_codes: true,
			buyer_country_code: 'GB',
			consent: { terms_accepted: true, terms_version: 'v2', terms_text: 'I agree to the terms.' },
			tax_id_collection: { enabled: false },
			disable_processor_recovery: true,
			metadata: { campaign: 'day1' },
		})
	})

	test('asUser attaches both X-Sylphx-Key and Bearer user token on all end-user doors', async () => {
		const f = fake([
			{ status: 200, body: { url: 'https://checkout.stripe.test/user_1', state: 'open' } },
			{
				status: 200,
				body: {
					name: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/chk_123`,
					guest: true,
					claimed: true,
					claimed_by: 'usr_123',
					claim_method: 'claim_secret',
					idempotent_replay: true,
				},
			},
			{ status: 200, body: { url: 'https://billing.stripe.test/portal_1' } },
			{ status: 200, body: { subject_id: 'usr_123', entitled: true, limit: '250' } },
			{ status: 200, body: { subject_id: 'org_cust_1', limit: '' } },
		])
		const anon = new Sylphx({ apiKey: PK, baseUrl: 'https://api.sylphx.com', fetch: f.fetch })
		const user = anon.asUser(USER_JWT)

		const created = await user.money.storefront.createUserCheckout({
			org: ORG,
			project: PROJECT,
			env: ENV,
			subject: { endUser: 'usr_123' },
			lineItems: [{ price: 'pro_monthly', quantity: 1 }],
			successUrl: 'https://app.example/done?session_id={CHECKOUT_SESSION_ID}',
			currencyCode: 'USD',
		})
		expect(created.url).toBe('https://checkout.stripe.test/user_1')

		const claimed = await user.money.storefront.claimCheckout({
			org: ORG,
			project: PROJECT,
			env: ENV,
			checkoutSession: 'cs_test_guest_123',
			claimSecret: 'clm_browser_proof_123',
		})
		expect(claimed.claimed).toBe(true)
		expect(claimed.claimedBy).toBe('usr_123')
		expect(claimed.idempotentReplay).toBe(true)

		const portal = await user.money.storefront.createUserPortal({
			org: ORG,
			project: PROJECT,
			env: ENV,
			subject: { endUser: 'usr_123' },
			returnUrl: 'https://app.example/settings/billing',
			mode: 'payment_method_only',
		})
		expect(portal.url).toBe('https://billing.stripe.test/portal_1')

		const mine = await user.money.storefront.getMyEntitlement({
			org: ORG,
			project: PROJECT,
			env: ENV,
			feature: 'pro.exports',
		})
		expect(mine).toEqual({ subjectId: 'usr_123', entitled: true, limit: '250' })

		const orgEnt = await user.money.storefront.getMyEntitlement({
			org: ORG,
			project: PROJECT,
			env: ENV,
			feature: 'team.seats',
			customerOrganization: 'org_cust_1',
		})
		expect(orgEnt.entitled).toBe(false)
		expect(orgEnt.subjectId).toBe('org_cust_1')

		expect(f.sent).toHaveLength(5)
		for (const req of f.sent) {
			expect(req.headers['x-sylphx-key']).toBe(PK)
			expect(req.headers.authorization).toBe(`Bearer ${USER_JWT}`)
			expect(req.headers['sylphx-effect-id']).toBeUndefined()
		}
		expect(f.sent[0]!.url.pathname).toBe(
			`/v1/money/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions:userCreate`,
		)
		expect(f.sent[0]!.body).toEqual({
			subject: { end_user: 'usr_123' },
			line_items: [{ price: 'pro_monthly', quantity: 1 }],
			success_url: 'https://app.example/done?session_id={CHECKOUT_SESSION_ID}',
			currency_code: 'USD',
		})
		expect(f.sent[1]!.url.pathname).toBe(
			`/v1/money/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/cs_test_guest_123:claim`,
		)
		expect(f.sent[1]!.body).toEqual({ claim_secret: 'clm_browser_proof_123' })
		expect(f.sent[2]!.url.pathname).toBe(
			`/v1/money/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/portal_sessions:userCreate`,
		)
		expect(f.sent[2]!.body).toEqual({
			subject: { end_user: 'usr_123' },
			return_url: 'https://app.example/settings/billing',
			mode: 'payment_method_only',
		})
		expect(f.sent[3]!.url.pathname).toBe(
			`/v1/money/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/entitlement_grants:getMine`,
		)
		expect(f.sent[3]!.url.searchParams.get('feature')).toBe('pro.exports')
		expect(f.sent[4]!.url.searchParams.get('customer_organization')).toBe('org_cust_1')
	})

	test('redeemCheckout supports keyless and claim_secret redemption with full receipt decoding', async () => {
		const f = fake([
			{
				status: 200,
				body: {
					checkout_session: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/chk_123`,
					mode: 'payment',
					paid: true,
					payment_status: 'paid',
					transaction_id: 'pi_test_123',
					amount_subtotal: '4900',
					amount_shipping: '0',
					amount_total: 4900,
					currency_code: 'USD',
					grant_token: 'eyJ.grant.sig',
					licence_tokens: [{ line: 0, token: 'eyJ.lic.sig' }],
					invoice_pdf_url: '/v1/money/checkout_sessions/cs_test_123/invoice.pdf?token=inv_1',
					settled_items: [
						{
							price_key: 'pro_once',
							product_key: 'pro',
							quantity: 1,
							unit_amount_minor: '4900',
							amount_subtotal_minor: '4900',
						},
					],
				},
			},
			{
				status: 200,
				body: {
					checkout_session: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/chk_trial`,
					mode: 'subscription',
					payment_status: 'no_payment_required',
					transaction_id: '',
				},
			},
		])
		const keyless = new Sylphx({ apiKey: '', baseUrl: 'https://api.sylphx.com', fetch: f.fetch })
		const paid = await keyless.money.storefront.redeemCheckout({
			checkoutSession: 'cs_test_123',
			claimSecret: 'clm_browser_proof_123',
		})
		expect(paid.paid).toBe(true)
		expect(paid.transactionId).toBe('pi_test_123')
		expect(paid.grantToken).toBe('eyJ.grant.sig')
		expect(paid.licenceTokens).toEqual([{ line: 0, token: 'eyJ.lic.sig' }])
		expect(paid.invoicePdfUrl).toBe(
			'/v1/money/checkout_sessions/cs_test_123/invoice.pdf?token=inv_1',
		)
		expect(paid.settledItems?.[0]?.priceKey).toBe('pro_once')
		expect(f.sent[0]!.url.pathname).toBe('/v1/money/checkout_sessions:redeem')
		expect(f.sent[0]!.headers.authorization).toBeUndefined()
		expect(f.sent[0]!.headers['x-sylphx-key']).toBeUndefined()
		expect(f.sent[0]!.headers['sylphx-effect-id']).toBeUndefined()
		expect(f.sent[0]!.body).toEqual({
			checkout_session: 'cs_test_123',
			claim_secret: 'clm_browser_proof_123',
		})

		const trial = await keyless.money.storefront.redeemCheckout({
			checkoutSession: 'cs_test_trial',
		})
		expect(trial.paid).toBe(false)
		expect(trial.paymentStatus).toBe('no_payment_required')
	})

	test('server checkoutSessions.claim calls the Resource API secret-key claim door', async () => {
		const f = fake([
			{
				status: 200,
				body: {
					name: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/chk_123`,
					guest: true,
					claimed: true,
					claimed_by: 'usr_999',
					claim_method: 'verified_email',
				},
			},
		])
		const server = new Sylphx({ apiKey: SK, baseUrl: 'https://api.sylphx.com', fetch: f.fetch })
		const res = await server.money.checkoutSessions.claim({
			name: `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/cs_test_guest_123`,
			claimSecret: 'clm_browser_proof_123',
			subject: { endUser: 'usr_999' },
		})
		expect(res.claimed).toBe(true)
		expect(res.claimedBy).toBe('usr_999')
		expect(f.sent[0]!.method).toBe('POST')
		expect(f.sent[0]!.url.pathname).toBe(
			`/v1/orgs/${ORG}/projects/${PROJECT}/envs/${ENV}/checkout_sessions/cs_test_guest_123:claim`,
		)
		expect(f.sent[0]!.headers.authorization).toBe(`Bearer ${SK}`)
		expect(f.sent[0]!.headers['x-sylphx-key']).toBeUndefined()
		expect(f.sent[0]!.headers['idempotency-key']).toBeDefined()
		expect(f.sent[0]!.body).toEqual({
			claim_secret: 'clm_browser_proof_123',
			subject: { end_user: 'usr_999' },
		})
	})

	test('publishableKey and asUser fail closed on secret keys or empty user tokens', () => {
		expect(() => new Sylphx({ publishableKey: SK })).toThrow(TypeError)
		const server = new Sylphx({ apiKey: SK })
		expect(() => server.asUser(USER_JWT)).toThrow(TypeError)
		const pub = new Sylphx({ publishableKey: PK })
		expect(() => pub.asUser('')).toThrow(TypeError)
	})
})

describe('Money server pillar wire contract', () => {
	const parent = `orgs/${ORG}/projects/${PROJECT}/envs/${ENV}`
	const baseUrl = 'https://api.example'
	const subject = { endUser: 'usr_123' }

	test('checkout and portal create scoped, idempotent sessions with unwrapped bodies', async () => {
		const checkout = 'https://pay.example/checkout'
		const portal = 'https://pay.example/portal'
		const { sent, fetch } = fake([
			{ status: 200, body: { url: checkout } },
			{ status: 200, body: { url: portal } },
		])
		const { money } = createSylphx({ apiKey: SK, baseUrl, env: parent, fetch })
		const successUrl = 'https://app.example/done'
		const returnUrl = 'https://app.example/billing'
		const session = await money.checkout.create({
			session: { subject, successUrl },
			sessionId: 'cs_1',
		})
		const redirect = await money.portal.create({ subject, returnUrl }, { sessionId: 'ps_1' })
		expect(session.url).toBe(checkout)
		expect(redirect.url).toBe(portal)
		expect(sent.map(({ url }) => url.href)).toEqual([
			`${baseUrl}/v1/${parent}/checkout_sessions?checkout_session_id=cs_1`,
			`${baseUrl}/v1/${parent}/portal_sessions?portal_session_id=ps_1`,
		])
		expect(sent.map(({ body }) => body)).toEqual([
			{ subject: { end_user: subject.endUser }, success_url: successUrl },
			{ subject: { end_user: subject.endUser }, return_url: returnUrl },
		])
		for (const request of sent) {
			expect(request.method).toBe('POST')
			expect(request.headers.authorization).toBe(`Bearer ${SK}`)
			expect(request.headers['idempotency-key']).toBeTruthy()
		}
	})

	test('subscriptions and usage invoices preserve filters and pagination without GET bodies', async () => {
		const { sent, fetch } = fake([
			{ status: 200, body: { customer_subscriptions: [{ uid: 'sub_1' }], next_page_token: 's2' } },
			{ status: 200, body: { usage_invoices: [{ uid: 'inv_1' }], next_page_token: 'i2' } },
		])
		const { money } = createSylphx({ apiKey: SK, baseUrl, env: parent, fetch })
		const filter = 'product_key = "pro"'
		const subs = await money.subscriptions.list({ parent, filter, pageSize: 5 })
		const invoices = await money.usage.invoices.list({ parent, pageToken: 'i+1' })
		expect(subs.customerSubscriptions?.[0]?.uid).toBe('sub_1')
		expect(subs.nextPageToken).toBe('s2')
		expect(invoices.usageInvoices?.[0]?.uid).toBe('inv_1')
		expect(invoices.nextPageToken).toBe('i2')
		expect(sent.map(({ url }) => url.pathname)).toEqual([
			`/v1/${parent}/customer_subscriptions`,
			`/v1/${parent}/usage_invoices`,
		])
		expect(sent.map(({ url }) => Object.fromEntries(url.searchParams))).toEqual([
			{ filter, page_size: '5' },
			{ page_token: 'i+1' },
		])
		for (const request of sent) {
			expect(request.method).toBe('GET')
			expect(request.body).toBeUndefined()
			expect(request.headers.authorization).toBe(`Bearer ${SK}`)
			expect(request.headers['idempotency-key']).toBeUndefined()
		}
	})
})
