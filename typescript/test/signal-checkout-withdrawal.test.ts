import { expect, test } from 'bun:test'
import { bindCheckoutAttribution, type SignalConsent } from '../src/signal.js'

const denied: SignalConsent = {
	analytics_storage: 'denied',
	ad_storage: 'denied',
	ad_user_data: 'denied',
	ad_personalization: 'denied',
}
const granted: SignalConsent = {
	...denied,
	analytics_storage: 'granted',
	ad_storage: 'granted',
	ad_user_data: 'granted',
	ad_personalization: 'granted',
}

test('withdrawal on the same checkout drops campaign and cookie data before rebinding', async () => {
	const requests: Request[] = []
	const ids = { checkoutSessionId: 'checkout_123' }
	const cookie = '_ga=GA1.2.12345.67890'
	let reads = 0
	const checkout = {
		apiKey: ['sylphx', 'pk', 'test'].join('_'),
		baseUrl: 'https://measurement.example.test',
		fetch: (async (url, init) => {
			requests.push(new Request(url, init))
			return Response.json(
				{
					binding_id: 'binding_123',
					checkout_session_id: ids.checkoutSessionId,
					processor_session_id: null,
					expires_at: '2030-01-01T00:00:00Z',
				},
				{ status: 201 },
			)
		}) as typeof fetch,
		readCookies: () => {
			reads++
			return cookie
		},
		attribution: { utm_campaign: 'Summer Launch' },
		pageLocation: new URL('https://example.com/landing'),
	}
	for (const storedChoice of ['granted', 'denied'] as const) {
		await bindCheckoutAttribution(ids, { ...checkout, privacy: { region: 'EU', storedChoice } })
	}
	expect(reads).toBe(1)
	expect(await requests[0]?.json()).toEqual({
		checkout_session_id: ids.checkoutSessionId,
		consent: granted,
		ga_client_id: '12345.67890',
		page_location: 'https://example.com/landing?utm_campaign=Summer+Launch',
	})
	expect(await requests[1]?.json()).toEqual({
		checkout_session_id: ids.checkoutSessionId,
		consent: { ...denied, meta_capi: 'denied' },
	})
})
