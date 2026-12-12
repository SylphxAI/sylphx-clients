import { describe, expect, test } from 'bun:test'
import { createDecipheriv } from 'node:crypto'
import {
	assertZeroPlaintextEnvelope,
	buildFieldAad,
	createSealedKv,
	createSealedSecrets,
	createZkKeyring,
	createZkRecordCodec,
	deriveZkKey,
	generateZkKey,
	inspectZkEnvelope,
} from '../src/zk.js'

describe('@sylphx/sdk/zk — local provider-blind Zero-Knowledge sealed mode', () => {
	test('seals and opens locally with zero network egress (blocks any global fetch)', async () => {
		const originalFetch = globalThis.fetch
		const fetchCalls: string[] = []
		globalThis.fetch = ((input: RequestInfo | URL) => {
			fetchCalls.push(String(input))
			throw new Error('network egress forbidden in local Zero-Knowledge sealed mode')
		}) as unknown as typeof fetch

		try {
			const ring = createZkKeyring({
				primary: 'client-v1',
				keys: { 'client-v1': generateZkKey() },
			})
			const secret = 'sk_live_never_leave_client_plaintext_999'
			const envelope = await ring.seal(secret, { aad: 'org_1:vault:item_1:token' })
			expect(envelope).not.toContain(secret)
			expect(assertZeroPlaintextEnvelope(envelope).kid).toBe('client-v1')
			expect(await ring.open(envelope, { aad: 'org_1:vault:item_1:token' })).toBe(secret)
			expect(fetchCalls).toEqual([])
		} finally {
			globalThis.fetch = originalFetch
		}
	})

	test('createSealedKv and createSealedSecrets transmit ZERO plaintext over the wire', async () => {
		const ring = createZkKeyring({ primary: 'k1', keys: { k1: generateZkKey() } })
		const wireLog: string[] = []
		const kvBacking = new Map<string, string>()
		const kv = createSealedKv(
			{
				async get(key) {
					return kvBacking.get(key) ?? null
				},
				async set(key, value) {
					wireLog.push(value)
					kvBacking.set(key, value)
				},
				async delete(key) {
					kvBacking.delete(key)
				},
			},
			ring,
			{ org: 'org_acme', namespace: 'sessions' },
		)

		const secretPayload = { ssn: '123-45-6789', token: 'ultra-secret-bearer' }
		const sealedKvVal = await kv.set('sess_1', secretPayload)
		expect(sealedKvVal.startsWith('sxzk1.k1.')).toBe(true)
		expect(wireLog[0]).not.toContain('123-45-6789')
		expect(wireLog[0]).not.toContain('ultra-secret-bearer')
		expect(await kv.get<typeof secretPayload>('sess_1')).toEqual(secretPayload)

		// Moving ciphertext to another key fails AAD check (prevents key-swap attacks)
		kvBacking.set('sess_2', sealedKvVal)
		await expect(kv.get('sess_2')).rejects.toThrow()

		const secretBacking = new Map<string, string>()
		const secrets = createSealedSecrets(
			{
				async get(name) {
					return secretBacking.get(name) ?? null
				},
				async put(name, ciphertext) {
					wireLog.push(ciphertext)
					secretBacking.set(name, ciphertext)
				},
			},
			ring,
			{ org: 'org_acme', scope: 'prod' },
		)

		const apiSecret = 'whsec_provider_blind_secret_value'
		const sealedSec = await secrets.put('STRIPE_WEBHOOK_SECRET', apiSecret)
		expect(sealedSec.startsWith('sxzk1.k1.')).toBe(true)
		expect(wireLog[1]).not.toContain(apiSecret)
		expect(await secrets.get('STRIPE_WEBHOOK_SECRET')).toBe(apiSecret)
	})

	test('createZkRecordCodec enforces org:table:id:field AAD and O(1) rewrap', async () => {
		const k1 = generateZkKey()
		const k2 = generateZkKey()
		const ring = createZkKeyring({ primary: 'k1', keys: { k1, k2 } })
		interface UserRow extends Record<string, unknown> {
			id: string
			email: string
			taxId: string | null
		}
		const codec = createZkRecordCodec<UserRow, 'email' | 'taxId'>(ring, {
			org: 'org_1',
			table: 'users',
			fields: ['email', 'taxId'],
		})
		expect(buildFieldAad({ org: 'org_1', table: 'users', id: 'u1', field: 'email' })).toBe(
			'org_1:users:u1:email',
		)

		const sealed = await codec.sealRecord('u1', {
			id: 'u1',
			email: 'alice@example.com',
			taxId: 'TAX-99',
		})
		expect(sealed.email).not.toContain('alice@example.com')
		expect(await codec.openRecord('u1', sealed)).toEqual({
			id: 'u1',
			email: 'alice@example.com',
			taxId: 'TAX-99',
		})

		// Cross-field and cross-row swap blocked
		await expect(codec.openRecord('u1', { ...sealed, email: sealed.taxId })).rejects.toThrow()
		await expect(codec.openRecord('u2', sealed)).rejects.toThrow()

		// O(1) key rotation without re-encrypting payload
		const rotated = await codec.rewrapRecord('u1', sealed, 'k2')
		expect(inspectZkEnvelope(rotated.email as string).kid).toBe('k2')
		expect((rotated.email as string).split('.')[3]).toBe((sealed.email as string).split('.')[3])
		expect(await codec.openRecord('u1', rotated)).toEqual({
			id: 'u1',
			email: 'alice@example.com',
			taxId: 'TAX-99',
		})
	})

	test('wire format is independently decryptable by node:crypto AES-256-GCM and PBKDF2 derives 32B KEK', async () => {
		const kekB64 = generateZkKey()
		const ring = createZkKeyring({ primary: 'interop-1', keys: { 'interop-1': kekB64 } })
		const aad = 'org_interop:records:rec_42'
		const envelope = await ring.seal('cross-runtime-plaintext', { aad })
		const [, kid, wrappedB64, payloadB64] = envelope.split('.') as [string, string, string, string]

		const kek = Buffer.from(kekB64, 'base64url')
		const wrapped = Buffer.from(wrappedB64, 'base64url')
		const dekDecipher = createDecipheriv('aes-256-gcm', kek, wrapped.subarray(0, 12))
		dekDecipher.setAAD(Buffer.from(`sxzk1:${kid}:${aad}`, 'utf8'))
		dekDecipher.setAuthTag(wrapped.subarray(wrapped.length - 16))
		const dek = Buffer.concat([
			dekDecipher.update(wrapped.subarray(12, wrapped.length - 16)),
			dekDecipher.final(),
		])

		const payload = Buffer.from(payloadB64, 'base64url')
		const dataDecipher = createDecipheriv('aes-256-gcm', dek, payload.subarray(0, 12))
		dataDecipher.setAAD(Buffer.from(aad, 'utf8'))
		dataDecipher.setAuthTag(payload.subarray(payload.length - 16))
		const plain = Buffer.concat([
			dataDecipher.update(payload.subarray(12, payload.length - 16)),
			dataDecipher.final(),
		]).toString('utf8')
		expect(plain).toBe('cross-runtime-plaintext')

		const derived = await deriveZkKey('passphrase', 'sylphx-zk-salt-16b', 100_000)
		expect(derived.byteLength).toBe(32)
	})
})
