# sylphx-mcp

The Sylphx 8-pillar Agent-Native MCP server: tools, resources, and prompts in
1:1 parity with `@sylphx/sdk` (`compute`, `data`, `security`, `flow`, `comms`,
`observe`, `ai`, `money`), generated from the same schema as the SDKs and CLI.

```sh
npx @sylphx/mcp          # or: sylphx mcp, or: cargo install sylphx-mcp && sylphx-mcp
npx @sylphx/mcp --pillars # inspect the 8-pillar tools, resources & prompts manifest
```

Register it with every MCP client on this machine (Claude Code, Codex,
Cursor, VS Code, Claude Desktop, Windsurf, Gemini CLI); safe to repeat,
`--remove` undoes it:

```sh
sylphx mcp setup         # or one client: sylphx mcp setup --client cursor
```

Or by hand (stdio):

```json
{ "mcpServers": { "sylphx": { "command": "npx", "args": ["-y", "@sylphx/mcp"], "env": { "SYLPHX_API_KEY": "sylphx_sk_…" } } } }
```

## 8-Pillar Agent-Native Capabilities

| Pillar | `@sylphx/sdk` | Highlights & Agent-Native MCP Tools |
|---|---|---|
| **Compute** | `sylphx.compute` | `compute_deploy_zero_config` (`release.releases.deploy`), `compute_sandbox_fork` (snapshot + forked lease), Hosting, Builds, Previews, Runners |
| **Data** | `sylphx.data` | `data_database_branch` (copy-on-write DB branching), `data_database_branches_list`, Postgres/HTTP SQL, Upstash KV, S3 Storage, Hybrid Search |
| **Security** | `sylphx.security` | `access_whoami`, `project_bootstrap_unclaimed`, OIDC Auth, Access/API keys, Secrets, KMS Keys, Credential Broker |
| **Flow** | `sylphx.flow` | `flow_workflow_inspect` (run + replay history for `sylphx.workflows.invocation.v1` / `step.v1`), Durable Workflows, Schedules, Events |
| **Comms** | `sylphx.comms` | Resend-grade transactional & batch email, mail domains, mailboxes, multi-channel notifications |
| **Observe** | `sylphx.observe` | Sentry-grade error groups, OpenTelemetry traces & structured logs, product analytics, OpenFeature flags |
| **AI** | `sylphx.ai` | OpenAI-compatible AI Gateway, Managed Agents & Sessions, `skill_load` (immutable `AgentVersion`), Memory stores |
| **Money** | `sylphx.money` | Checkout, Portal, Subscriptions, Credits, Entitlements, Usage Metering, Platform Billing |

## Tools, Resources & Prompts

- **Core & Meta Tools**: lead offer core tools (`access_whoami`,
  `access_projects_create`, `data_databases_create`, `workflows_start`, …) plus
  `sylphx_search_methods` (with optional `pillar` filter),
  `sylphx_describe_method`, and `sylphx_call`. Destructive calls require
  `confirm: true`.
- **8-Pillar High-Level Tools**: `sylphx_pillars_overview`,
  `sylphx_diagnose_protocols` (offline catalog + live read-only environment
  probes across all drop-in protocols), `compute_deploy_zero_config`,
  `compute_sandbox_fork`, `data_database_branch`, `data_database_branches_list`,
  and `flow_workflow_inspect`.
- **MCP Resources**: `sylphx://pillars`, `sylphx://pillars/{pillar}`,
  `sylphx://protocols/drop-in`, and `sylphx://catalog/{method_id}` (respecting
  served flags and remote read-only boundaries).
- **MCP Prompts**: `deploy_zero_config`, `branch_database_for_preview`,
  `fork_sandbox_experiment`, `inspect_durable_workflow`,
  `diagnose_drop_in_protocols`, `audit_security_posture`,
  `triage_production_incident`, and `wire_monetization_and_ai`.
- **Pinned Skills & Knowledge**: `skill_load` loads one skill from an immutable
  `AgentVersion` pinned by the session. `knowledge_search` is exposed when the
  Knowledge service is served.
- **Docs Tools**: `docs_search` and `docs_read`, read-only, when
  `SYLPHX_DOCS_INDEX` names a search index of the key's environment (and
  `SYLPHX_DOCS_SOURCE` a source, when the index holds several).

```sh
sylphx data docs sync --index docs --revision "$GITHUB_SHA" README.md 'docs/**/*.md'
sylphx data docs search --index docs rate limits    # docs/api/limits.md:42  Limits > Rate limits
sylphx data docs read --index docs docs/api/limits.md --lines 40-60
```

The stdio protocol is [rmcp](https://github.com/modelcontextprotocol/rust-sdk),
the official Rust MCP SDK, through
[`sylphx-mcp-kit`](https://github.com/SylphxAI/mcp-kit), the stack every
Sylphx MCP server shares.

Generated from the Sylphx schema registry; `generated/tools.json` is
`sylphx-gen` output.
