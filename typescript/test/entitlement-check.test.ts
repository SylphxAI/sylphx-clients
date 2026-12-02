import { expect, test } from 'bun:test'
import { MoneyApi } from '../src/money.js'
import { Client } from '../src/runtime.js'

const parent = 'orgs/org_a/projects/prj_a/envs/env_a'
const subject = { endUser: 'user_a' }
const granted = { entitled: true, decision: 'entitled', entitlement_grant: 'grant_a' }
const denied = { decision: 'not_entitled' }

const money = (respond: (url: URL) => Response) =>
	new MoneyApi(
		new Client({
			apiKey: 'fixture',
			baseUrl: 'https://api.example.test',
			fetch: async (url) => respond(url),
		}),
	).entitlementGrants

test('a successful entitlement check restores an omitted false and preserves a grant', async () => {
	for (const wire of [
		denied,
		{ ...denied, entitled: false },
		{ ...denied, entitled: null },
		granted,
	]) {
		const check = money((url) => {
			expect(url.pathname).toBe('/v1/orgs/org_a/projects/prj_a/envs/env_a/entitlement_grants:check')
			return Response.json(wire)
		})
		const result = await check.check({ parent, subject, feature: 'feature_a' })
		expect(result.entitled).toBe(wire === granted)
		expect(result.decision).toBe(wire.decision)
		if (wire === granted) expect(result.entitlementGrant).toBe('grant_a')
	}
})

test('batch checks default each decision independently and preserve result order', async () => {
	const check = money(() => Response.json({ results: [denied, granted, denied] }))
	const result = await check.batchCheck({ parent, subject, features: ['a', 'b', 'a'] })
	expect(result.results).toEqual([
		{ entitled: false, decision: 'not_entitled' },
		{ entitled: true, decision: 'entitled', entitlementGrant: 'grant_a' },
		{ entitled: false, decision: 'not_entitled' },
	])
})

test('a refused entitlement check stays an error, not a negative decision', async () => {
	const check = money(() => Response.json({ code: 'PERMISSION_DENIED' }, { status: 403 }))
	await expect(check.check({ parent, subject, feature: 'feature_a' })).rejects.toMatchObject({
		status: 403,
	})
})
