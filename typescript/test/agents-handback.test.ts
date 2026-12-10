import { expect, test } from 'bun:test'
import { Sylphx } from '../src/index.js'

test('session handback and attachment helpers keep writes off GET and carry only patch bytes', async () => {
	const name = 'orgs/o/projects/p/envs/e/agent_sessions/s'
	const workspace_diff = { format: 'git_unified_diff_v1', byte_size: 5 }
	const patch = 'cGF0Y2g='
	const client = new Sylphx({
		fetch: async (url, init) => {
			switch (url.pathname) {
				case `/v1/${name}:handback`:
					expect(init.method).toBe('POST')
					expect(JSON.parse(String(init.body))).toEqual({ destination_id: 'local' })
					return Response.json({ snapshot: patch, snapshot_sha256: 'digest' })
				case `/v1/${name}:uploadWorkspaceDiff`:
					expect(init.method).toBe('POST')
					expect(JSON.parse(String(init.body))).toEqual({ workspace_diff, patch })
					return Response.json({})
				case `/v1/${name}:downloadWorkspaceDiff`:
					expect(init.method).toBe('GET')
					expect(init.body).toBeUndefined()
					return Response.json({ patch })
				default:
					throw new Error(`Unexpected path ${url.pathname}`)
			}
		},
	})
	const sessions = client.agents.agentSessions
	expect((await sessions.handback({ name, destinationId: 'local' })).snapshot).toBe(patch)
	await sessions.uploadWorkspaceDiff({ name, workspaceDiff: workspace_diff, patch })
	expect(await sessions.downloadWorkspaceDiff({ name })).toEqual({ patch })
})
