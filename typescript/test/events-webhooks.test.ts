// @sylphx/sdk/events/webhooks: Standard Webhooks verification of Events deliveries.

import { describe, expect, test } from 'bun:test'
import { signWebhook, verifyWebhook, WebhookVerifyError } from '../src/events/webhooks.js'

// The Standard Webhooks reference vector (shared by the reference libraries).
// Public test values, not credentials.
const SECRET = 'whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw' // gitleaks:allow
const ID = 'msg_p5jXN8AQM9LWM0D4loKWxJek' // gitleaks:allow
const TS = 1614265330
const BODY = '{"test": 2432232314}'
const SIGNATURE = 'v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE='

function headers(signature: string, timestamp = TS, id = ID) {
	return {
		'webhook-id': id,
		'webhook-timestamp': String(timestamp),
		'webhook-signature': signature,
	}
}

async function refusal(promise: Promise<unknown>): Promise<string> {
	try {
		await promise
	} catch (error) {
		expect(error).toBeInstanceOf(WebhookVerifyError)
		return (error as WebhookVerifyError).code
	}
	throw new Error('expected a refusal')
}

describe('verifyWebhook', () => {
	test('signs and verifies the reference vector', async () => {
		expect(await signWebhook(SECRET, ID, TS, BODY)).toBe(SIGNATURE)
		const event = await verifyWebhook<{ test: number }>(BODY, headers(SIGNATURE), SECRET, {
			now: TS + 10,
		})
		expect(event.test).toBe(2432232314)
	})

	test('reads Headers objects and bytes bodies', async () => {
		const h = new Headers(headers(SIGNATURE))
		const event = await verifyWebhook(new TextEncoder().encode(BODY), h, SECRET, { now: TS })
		expect(event).toEqual({ test: 2432232314 })
	})

	test('accepts any one of several signatures during a secret rotation', async () => {
		const other = `whsec_${btoa('another-endpoint-secret-0123456')}`
		const both = `${await signWebhook(other, ID, TS, BODY)} ${SIGNATURE}`
		await verifyWebhook(BODY, headers(both), SECRET, { now: TS })
		await verifyWebhook(BODY, headers(both), other, { now: TS })
		const third = `whsec_${btoa('a-third-secret-that-never-signed')}`
		expect(await refusal(verifyWebhook(BODY, headers(both), third, { now: TS }))).toBe('signature')
	})

	test('refuses a timestamp outside five minutes, a changed body or id, and missing headers', async () => {
		expect(await refusal(verifyWebhook(BODY, headers(SIGNATURE), SECRET, { now: TS + 301 }))).toBe(
			'timestamp',
		)
		await verifyWebhook(BODY, headers(SIGNATURE), SECRET, { now: TS - 300 })
		expect(
			await refusal(verifyWebhook('{"test": 1}', headers(SIGNATURE), SECRET, { now: TS })),
		).toBe('signature')
		expect(
			await refusal(verifyWebhook(BODY, headers(SIGNATURE, TS, 'msg_other'), SECRET, { now: TS })),
		).toBe('signature')
		expect(await refusal(verifyWebhook(BODY, { 'webhook-id': ID }, SECRET, { now: TS }))).toBe(
			'malformed',
		)
		expect(
			await refusal(
				verifyWebhook(BODY, { ...headers(SIGNATURE), 'webhook-timestamp': 'soon' }, SECRET, {
					now: TS,
				}),
			),
		).toBe('malformed')
	})

	test('matches shared cross-SDK UTF-8 CloudEvent and >64-byte key vectors with Rust sylphx::events::webhooks', async () => {
		// Shared cross-SDK vector A: UTF-8 CloudEvent payload
		const utf8Secret = 'whsec_c3lscGh4X3Rlc3Rfd2ViaG9va19zZWNyZXRfMzJi' // gitleaks:allow
		const utf8Id = 'msg_01m9money_settled_utf8' // gitleaks:allow
		const utf8Ts = 1765195200
		const utf8Body =
			'{"id":"evt_01m9test","type":"money.checkout.settled","data":{"amount":"1999","label":"Pro — 專業版"}}'
		const utf8Sig = 'v1,njOWiWVFZGqxh6QXw2RyO+Az73lZpmiCZIks7lB3Bxk='
		expect(await signWebhook(utf8Secret, utf8Id, utf8Ts, utf8Body)).toBe(utf8Sig)
		const verified = await verifyWebhook<{ id: string; data: { label: string } }>(
			utf8Body,
			headers(utf8Sig, utf8Ts, utf8Id),
			utf8Secret,
			{ now: utf8Ts },
		)
		expect(verified.data.label).toBe('Pro — 專業版')

		// Shared cross-SDK vector B: RFC 2104 >64-byte key (80 x 0x42)
		const longSecret =
			'whsec_QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI=' // gitleaks:allow
		const longId = 'msg_01m9long_key_vector' // gitleaks:allow
		const longBody = '{"type":"events.ping","ok":true}'
		const longSig = 'v1,AtCWY9RHaHmyogC3uYT6URjE22x2u11CXQCHhpFYwsk='
		expect(await signWebhook(longSecret, longId, utf8Ts, longBody)).toBe(longSig)
		const longEvent = await verifyWebhook<{ ok: boolean }>(
			longBody,
			headers(`v2,ignored ${longSig}`, utf8Ts, longId),
			longSecret,
			{ now: utf8Ts },
		)
		expect(longEvent.ok).toBe(true)
	})
})
