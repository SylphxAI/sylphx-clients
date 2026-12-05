import { describe, expect, it } from 'bun:test'
import {
	AiModelAliasesClient,
	deleteModelAlias,
	getModelAlias,
	listModelAliases,
	listModelAliasRevisions,
	rollbackModelAlias,
	upsertModelAlias,
} from '../src/ai-model-aliases.js'
import type { FetchLike } from '../src/runtime.js'

describe('@sylphx/sdk ai-model-aliases', () => {
	it('dispatches list/get/upsert/revisions/rollback/delete with bearer auth and normalized slugs', async () => {
		const seen: Array<{ method: string; url: string; auth: string | null; body?: string }> = []
		const mockFetch: FetchLike = async (input, init) => {
			const url = input instanceof URL ? input.toString() : String(input)
			const headers = new Headers(init?.headers)
			seen.push({
				method: init?.method ?? 'GET',
				url,
				auth: headers.get('authorization'),
				body: init?.body ? String(init.body) : undefined,
			})
			return new Response(JSON.stringify({ object: 'ok', data: [] }), {
				status: 200,
				headers: { 'content-type': 'application/json' },
			})
		}

		const opts = {
			baseUrl: 'https://api.sylphx.com',
			apiKey: 'sylphx_sk_test_alias',
			fetch: mockFetch,
		}

		await listModelAliases(opts, { projectId: 'prj_123', includeOrgDefaults: true })
		await getModelAlias(opts, 'alias/prod-fast', { projectId: 'prj_123', resolve: true })
		await upsertModelAlias(opts, {
			slug: 'alias/prod-fast',
			projectId: 'prj_123',
			targets: [
				{ model_id: 'openai/gpt-6.1-terra', weight_bps: 9000 },
				{ model_id: 'google/gemini-4-carbon-high', weight_bps: 1000 },
			],
			reason: 'canary 10%',
		})
		await listModelAliasRevisions(opts, 'prod-fast', { projectId: 'prj_123', limit: 25 })
		await rollbackModelAlias(opts, {
			slug: 'prod-fast',
			revision: 1,
			projectId: 'prj_123',
			reason: 'rollback canary',
		})
		await deleteModelAlias(opts, { slug: 'prod-fast', projectId: 'prj_123', reason: 'done' })

		const client = new AiModelAliasesClient(opts)
		await client.list()

		expect(
			seen.map((s) => `${s.method} ${new URL(s.url).pathname}${new URL(s.url).search}`),
		).toEqual([
			'GET /v1/ai/model-aliases?project_id=prj_123&include_org_defaults=true',
			'GET /v1/ai/model-aliases/prod-fast?project_id=prj_123&resolve=true',
			'PUT /v1/ai/model-aliases/prod-fast',
			'GET /v1/ai/model-aliases/prod-fast/revisions?project_id=prj_123&limit=25',
			'POST /v1/ai/model-aliases/prod-fast/rollback',
			'DELETE /v1/ai/model-aliases/prod-fast?project_id=prj_123',
			'GET /v1/ai/model-aliases',
		])
		expect(seen.every((s) => s.auth === 'Bearer sylphx_sk_test_alias')).toBe(true)
	})

	it('rejects malformed slugs and invalid rollback revisions before network calls', async () => {
		const unreachableFetch: FetchLike = async () => {
			throw new Error('network should not be called')
		}
		const opts = {
			baseUrl: 'https://api.sylphx.com',
			apiKey: 'sylphx_sk_test_alias',
			fetch: unreachableFetch,
		}
		expect(() => getModelAlias(opts, 'BadCaps')).toThrow(TypeError)
		expect(() => rollbackModelAlias(opts, { slug: 'prod-fast', revision: 0 })).toThrow(TypeError)
	})
})
