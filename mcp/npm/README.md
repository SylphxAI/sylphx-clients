# @sylphx/mcp

The Sylphx 8-pillar Agent-Native MCP server: tools, resources, and prompts in
1:1 parity with `@sylphx/sdk` (`compute`, `data`, `security`, `flow`, `comms`,
`observe`, `ai`, `money`), backed by `sylphx mcp`.

```sh
npx -y @sylphx/mcp           # start MCP server over stdio
npx -y @sylphx/mcp --pillars # inspect the 8-pillar manifest (JSON)
sylphx mcp setup             # auto-register with Claude Code, Codex, Cursor, VS Code, Windsurf, Gemini CLI
```

MCP client configuration (stdio):

```json
{ "mcpServers": { "sylphx": { "command": "npx", "args": ["-y", "@sylphx/mcp"], "env": { "SYLPHX_API_KEY": "sylphx_sk_…" } } } }
```

- **All 8 Pillars**: `compute`, `data`, `security`, `flow`, `comms`, `observe`,
  `ai`, and `money`, with `sylphx_pillars_overview` and
  `sylphx_diagnose_protocols` for drop-in protocol diagnostics.
- **Agent-Native Workflows**: `compute_deploy_zero_config`,
  `compute_sandbox_fork`, `data_database_branch`,
  `data_database_branches_list`, `flow_workflow_inspect`, and
  `project_bootstrap_unclaimed`.
- **MCP Resources & Prompts**: `sylphx://pillars`, `sylphx://pillars/{pillar}`,
  `sylphx://protocols/drop-in`, `sylphx://catalog/{method_id}`, plus 8 curated
  prompts across all pillars.
- **Full API Catalog**: `sylphx_search_methods` (with optional `pillar` filter),
  `sylphx_describe_method`, and `sylphx_call`. Destructive calls require
  `confirm: true`.

Generated from the Sylphx schema registry; `generated/tools.json` is
`sylphx-gen` output.
