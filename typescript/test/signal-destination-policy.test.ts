import { expect, test } from 'bun:test'
import { bindCheckoutAttribution, type SignalPrivacy } from '../src/signal.js'

const checkout = { checkoutSessionId: 'checkout_fixture' }
const baseUrl = 'https://measurement.example.test'
const apiKey = ['sylphx', 'sk', 'fixture'].join('_')
const headers = new Headers({ 'Sec-GPC': '1', 'User-Agent': 'Buyer/1.0' })
const receipt = {
	binding_id: 'fixture',
	checkout_session_id: checkout.checkoutSessionId,
	processor_session_id: null,
	expires_at: '2030-01-01',
}

const mockFetch = (send: (...args: Parameters<typeof fetch>) => ReturnType<typeof fetch>) =>
	Object.assign(send, { preconnect: () => undefined })

test('server Sec-GPC independently vetoes a regional and explicit destination grant', async () => {
	let reads = 0
	await bindCheckoutAttribution(checkout, {
		apiKey,
		baseUrl,
		headers,
		privacy: { region: 'US', storedChoice: 'granted', meta_capi: 'granted' },
		readCookies: () => {
			reads++
			return '_fbp=fb.1.1.1'
		},
		fetch: mockFetch(async (_url, init) => {
			expect(JSON.parse(String(init?.body))).toEqual({
				checkout_session_id: checkout.checkoutSessionId,
				gpc: true,
				consent: {
					analytics_storage: 'denied',
					ad_storage: 'denied',
					ad_user_data: 'denied',
					ad_personalization: 'denied',
					meta_capi: 'denied',
				},
			})
			return Response.json(receipt)
		}),
	})
	expect(reads).toBe(0)
})

test('withdrawal during cookie snapshot aborts before dispatch', async () => {
	const privacy: SignalPrivacy = { region: 'US', meta_capi: 'granted' }
	let sends = 0
	await expect(
		bindCheckoutAttribution(checkout, {
			apiKey,
			baseUrl,
			privacy,
			readCookies: () => {
				privacy.meta_capi = 'denied'
				return '_fbp=fb.1.1.1'
			},
			fetch: mockFetch(async () => {
				sends++
				return Response.json(receipt)
			}),
		}),
	).rejects.toMatchObject({ name: 'AbortError' })
	expect(sends).toBe(0)
})
