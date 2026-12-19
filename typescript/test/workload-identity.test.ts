import { afterEach, describe, expect, it } from 'bun:test'
import { createSylphx, resolveEnvParent } from '../src/pillars/index.js'
import { Client } from '../src/runtime.js'
import { inferEnvironmentFromEnv, parseSylphxSecretUrl } from '../src/workload-identity.js'

const SAVED_ENV = { ...process.env }

function resetEnv() {
	for (const k of [
		'SYLPHX_API_KEY',
		'SYLPHX_SECRET_URL',
		'SYLPHX_BASE_URL',
		'SYLPHX_URL',
		'SYLPHX_PUBLISHABLE_KEY',
		'SYLPHX_ENVIRONMENT',
		'SYLPHX_ORG_ID',
		'SYLPHX_ORG_SLUG',
		'SYLPHX_PROJECT_ID',
		'SYLPHX_PROJECT_UID',
		'SYLPHX_ENVIRONMENT_ID',
		'SYLPHX_ENVIRONMENT_UID',
		'SYLPHX_ENV',
	]) {
		if (SAVED_ENV[k] === undefined) delete process.env[k]
		else process.env[k] = SAVED_ENV[k]
	}
}

afterEach(() => {
	resetEnv()
})

const DEMO_KEY = ['sylphx', 'sk', 'demo'].join('_')
const ALT_KEY = ['sylphx', 'sk', 'alt'].join('_')

describe('parseSylphxSecretUrl', () => {
	it('parses sylphx://<key>@<host> into apiKey and https baseUrl', () => {
		expect(parseSylphxSecretUrl(`sylphx://${DEMO_KEY}@api.sylphx.com`)).toEqual({
			apiKey: DEMO_KEY,
			baseUrl: 'https://api.sylphx.com',
		})
	})

	it('parses http:// local dev URLs and bare keys', () => {
		expect(parseSylphxSecretUrl(`http://${DEMO_KEY}@127.0.0.1:8080`)).toEqual({
			apiKey: DEMO_KEY,
			baseUrl: 'http://127.0.0.1:8080',
		})
		expect(parseSylphxSecretUrl(DEMO_KEY)).toEqual({
			apiKey: DEMO_KEY,
		})
	})
})

describe('zero-config Client & pillar env resolution', () => {
	it('reads SYLPHX_SECRET_URL silently without stderr spam and applies host + key', async () => {
		delete process.env.SYLPHX_API_KEY
		delete process.env.SYLPHX_BASE_URL
		process.env.SYLPHX_SECRET_URL = `sylphx://${DEMO_KEY}@edge.sylphx.test`

		const warnings: string[] = []
		const origWarn = console.warn
		console.warn = (...args: unknown[]) => warnings.push(args.join(' '))
		try {
			let seenUrl = ''
			let seenAuth = ''
			const client = new Client({
				workloadIdentity: false,
				fetch: async (input, init) => {
					seenUrl = input.toString()
					seenAuth = new Headers(init.headers).get('authorization') ?? ''
					return new Response(JSON.stringify({ ok: true }), {
						status: 200,
						headers: { 'content-type': 'application/json' },
					})
				},
			})
			await client.call({ method: 'GET', path: '/v1/test', mutation: false })
			expect(seenUrl).toBe('https://edge.sylphx.test/v1/test')
			expect(seenAuth).toBe(`Bearer ${DEMO_KEY}`)
			expect(warnings).toEqual([])
		} finally {
			console.warn = origWarn
		}
	})

	it('auto-infers environment parent from SYLPHX_ENVIRONMENT or canonical IDs', () => {
		process.env.SYLPHX_ENVIRONMENT = 'orgs/org_1/projects/prj_2/envs/env_3'
		expect(inferEnvironmentFromEnv(process.env)).toBe('orgs/org_1/projects/prj_2/envs/env_3')
		expect(resolveEnvParent({})).toBe('orgs/org_1/projects/prj_2/envs/env_3')

		delete process.env.SYLPHX_ENVIRONMENT
		process.env.SYLPHX_ORG_ID = 'org_a'
		process.env.SYLPHX_PROJECT_ID = 'prj_b'
		process.env.SYLPHX_ENVIRONMENT_ID = 'env_c'
		const sx = createSylphx({ apiKey: DEMO_KEY, workloadIdentity: false })
		expect(sx.config.env).toBe('orgs/org_a/projects/prj_b/envs/env_c')
		expect(resolveEnvParent(sx.config)).toBe('orgs/org_a/projects/prj_b/envs/env_c')
	})

	it('respects explicit apiKey and baseUrl over SYLPHX_SECRET_URL', async () => {
		process.env.SYLPHX_SECRET_URL = `sylphx://${DEMO_KEY}@url.sylphx.test`
		let seenUrl = ''
		let seenAuth = ''
		const client = new Client({
			apiKey: ALT_KEY,
			baseUrl: 'https://explicit.sylphx.test',
			workloadIdentity: false,
			fetch: async (input, init) => {
				seenUrl = input.toString()
				seenAuth = new Headers(init.headers).get('authorization') ?? ''
				return new Response(JSON.stringify({}), {
					status: 200,
					headers: { 'content-type': 'application/json' },
				})
			},
		})
		await client.call({ method: 'GET', path: '/v1/ping', mutation: false })
		expect(seenUrl).toBe('https://explicit.sylphx.test/v1/ping')
		expect(seenAuth).toBe(`Bearer ${ALT_KEY}`)
	})
})
