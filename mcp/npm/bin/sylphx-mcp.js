#!/usr/bin/env node
// `npx @sylphx/mcp`: the Sylphx 8-pillar Agent-Native MCP server over stdio,
// backed by `sylphx mcp` of the native CLI binary.

import { spawn } from 'node:child_process'

const PILLAR_SUMMARY = {
	package: '@sylphx/mcp',
	sdk_parity: '@sylphx/sdk',
	pillars: [
		{
			id: 'compute',
			sdk: 'sylphx.compute',
			highlights: [
				'Zero-config deploy & rollback',
				'MicroVM sandbox snapshot & fork',
				'Preview environments',
			],
		},
		{
			id: 'data',
			sdk: 'sylphx.data',
			highlights: [
				'Managed Postgres & HTTP SQL',
				'Copy-on-write DB branching',
				'Upstash-compatible KV',
				'S3 storage & hybrid search',
			],
		},
		{
			id: 'security',
			sdk: 'sylphx.security',
			highlights: [
				'OIDC/Clerk-style Auth',
				'Access & API keys',
				'Secrets, KMS & Credential Broker',
			],
		},
		{
			id: 'flow',
			sdk: 'sylphx.flow',
			highlights: [
				'Durable workflows (defineWorkflow)',
				'Run & replay history inspection',
				'Schedules & Standard-Webhooks',
			],
		},
		{
			id: 'comms',
			sdk: 'sylphx.comms',
			highlights: [
				'Resend-grade transactional & batch email',
				'Multi-channel notifications & mail domains',
			],
		},
		{
			id: 'observe',
			sdk: 'sylphx.observe',
			highlights: [
				'Sentry-grade error groups',
				'OpenTelemetry traces & logs',
				'Analytics & OpenFeature flags',
			],
		},
		{
			id: 'ai',
			sdk: 'sylphx.ai',
			highlights: [
				'OpenAI-compatible AI Gateway',
				'Managed agents & pinned skills',
				'Memory stores',
			],
		},
		{
			id: 'money',
			sdk: 'sylphx.money',
			highlights: [
				'Checkout, subscriptions & portal',
				'Entitlements & usage metering',
				'Platform billing',
			],
		},
	],
	agent_tools: [
		'sylphx_pillars_overview',
		'sylphx_diagnose_protocols',
		'compute_deploy_zero_config',
		'compute_sandbox_fork',
		'data_database_branch',
		'data_database_branches_list',
		'flow_workflow_inspect',
		'project_bootstrap_unclaimed',
	],
	resources: [
		'sylphx://pillars',
		'sylphx://pillars/{pillar}',
		'sylphx://protocols/drop-in',
		'sylphx://catalog/{method_id}',
	],
	prompts: [
		'deploy_zero_config',
		'branch_database_for_preview',
		'fork_sandbox_experiment',
		'inspect_durable_workflow',
		'diagnose_drop_in_protocols',
		'audit_security_posture',
		'triage_production_incident',
		'wire_monetization_and_ai',
	],
}

const args = process.argv.slice(2)

if (args.includes('--help') || args.includes('-h')) {
	console.log(`@sylphx/mcp — 8-pillar Agent-Native Sylphx MCP server (stdio)

Usage:
  npx -y @sylphx/mcp                 Start the MCP server over stdio (runs \`sylphx mcp\`)
  npx -y @sylphx/mcp --pillars       Print the 8-pillar tools, resources & prompts manifest (JSON)
  npx -y @sylphx/mcp --version       Print the underlying Sylphx CLI version
  sylphx mcp setup                   Auto-register with Claude Code, Codex, Cursor, VS Code, Windsurf, Gemini CLI

Environment:
  SYLPHX_API_KEY       Access key (optional; without it, search, describe, pillars, diagnostics & unclaimed bootstrap still work)
  SYLPHX_BASE_URL      Optional API origin override
  SYLPHX_DOCS_INDEX    Optional Search index id to enable docs_search and docs_read
  SYLPHX_DOCS_SOURCE   Optional docs source filter when one index holds multiple sources

MCP client config:
  { "mcpServers": { "sylphx": { "command": "npx", "args": ["-y", "@sylphx/mcp"], "env": { "SYLPHX_API_KEY": "sylphx_sk_..." } } } }`)
	process.exit(0)
}

if (args.includes('--pillars')) {
	console.log(JSON.stringify(PILLAR_SUMMARY, null, 2))
	process.exit(0)
}

if (args.includes('--version') || args.includes('-V')) {
	// The server is the CLI's `sylphx mcp`; its version is the CLI's.
	args.splice(0, args.length, '--version')
}

let bin
try {
	const { binaryPath } = await import('@sylphx/cli/resolve')
	bin = binaryPath()
} catch (error) {
	console.error(error.message)
	process.exit(1)
}
const child = spawn(bin, args[0] === '--version' ? args : ['mcp', ...args], { stdio: 'inherit' })
child.on('error', (error) => {
	console.error(`failed to run ${bin}: ${error.message}`)
	process.exit(1)
})
child.on('exit', (code, signal) => {
	if (signal) process.kill(process.pid, signal)
	else process.exit(code ?? 1)
})
