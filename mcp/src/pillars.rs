//! 8-pillar Agent-Native MCP surface in parity with `@sylphx/sdk`
//! (`clients/typescript/src/pillars/{compute,data,security,flow,comms,observe,ai,money}.ts`).
//!
//! Exposes:
//! - Typed 8-pillar registry ([`PillarId`], [`PillarSpec`], [`DropInProtocol`]);
//! - High-level agent-native MCP tools across all 8 pillars (zero-config deploy,
//!   DB branching, sandbox fork, durable workflow inspection, and drop-in
//!   protocol diagnostics) respecting [`Mode::Local`] vs [`Mode::RemoteReadOnly`];
//! - MCP Resources (`sylphx://pillars`, `sylphx://pillars/{pillar}`,
//!   `sylphx://protocols/drop-in`, and `sylphx://catalog/{method_id}`);
//! - Curated MCP Prompts covering all 8 pillars.

use serde_json::{json, Map, Value};
use sylphx::{HttpRequest, Transport};

use crate::{error_result, is_served, remote_callable, tool_error, tool_ok, Mode, Server};

/// The 8 unified Sylphx product pillars, matching `createSylphx(...)` in `@sylphx/sdk`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PillarId {
    Compute,
    Data,
    Security,
    Flow,
    Comms,
    Observe,
    Ai,
    Money,
}

impl PillarId {
    /// All 8 pillars in canonical SDK order.
    pub const ALL: [PillarId; 8] = [
        Self::Compute,
        Self::Data,
        Self::Security,
        Self::Flow,
        Self::Comms,
        Self::Observe,
        Self::Ai,
        Self::Money,
    ];

    /// Canonical lowercase identifier (`compute`, `data`, ...).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::Data => "data",
            Self::Security => "security",
            Self::Flow => "flow",
            Self::Comms => "comms",
            Self::Observe => "observe",
            Self::Ai => "ai",
            Self::Money => "money",
        }
    }

    /// Parses a pillar identifier (case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compute" => Some(Self::Compute),
            "data" => Some(Self::Data),
            "security" => Some(Self::Security),
            "flow" => Some(Self::Flow),
            "comms" => Some(Self::Comms),
            "observe" => Some(Self::Observe),
            "ai" => Some(Self::Ai),
            "money" => Some(Self::Money),
            _ => None,
        }
    }

    /// Returns the static specification for this pillar.
    pub const fn spec(self) -> &'static PillarSpec {
        &PILLAR_SPECS[self as usize]
    }
}

/// One drop-in protocol compatibility surface exposed by a pillar.
#[derive(Clone, Copy, Debug)]
pub struct DropInProtocol {
    pub id: &'static str,
    pub pillar: PillarId,
    pub name: &'static str,
    pub replaces: &'static str,
    pub wire_or_sdk: &'static str,
    pub endpoint_or_methods: &'static [&'static str],
    /// Read-only catalog method used for live diagnostics when an environment is supplied.
    pub probe_method: &'static str,
    /// Whether the probe method expects a `parent` (`orgs/.../envs/...`) argument.
    pub probe_needs_parent: bool,
}

/// Static specification of one Sylphx product pillar.
#[derive(Clone, Copy, Debug)]
pub struct PillarSpec {
    pub id: PillarId,
    pub title: &'static str,
    pub sdk_entrypoint: &'static str,
    pub summary: &'static str,
    pub services: &'static [&'static str],
    pub lead_methods: &'static [&'static str],
    pub protocols: &'static [DropInProtocol],
    pub agent_tips: &'static [&'static str],
}

const COMPUTE_PROTOCOLS: &[DropInProtocol] = &[
    DropInProtocol {
        id: "zero-config-deploy",
        pillar: PillarId::Compute,
        name: "Zero-Config Deploy & Rollback",
        replaces: "Vercel / Fly.io / Railway",
        wire_or_sdk: "sylphx.compute.deploy() / release.releases.deploy",
        endpoint_or_methods: &[
            "release.releases.deploy",
            "release.releases.rollback",
            "hosting.services.list",
            "hosting.previews.create",
        ],
        probe_method: "hosting.services.list",
        probe_needs_parent: true,
    },
    DropInProtocol {
        id: "sandbox-microvm-fork",
        pillar: PillarId::Compute,
        name: "Sandbox MicroVM Snapshot & Fork",
        replaces: "E2B / Modal Sandboxes",
        wire_or_sdk: "sylphx.compute.sandboxes.createLease({ spec: { sourceSnapshot } })",
        endpoint_or_methods: &[
            "sandboxes.snapshots.create",
            "sandboxes.leases.create",
            "sandboxes.leases.exec",
        ],
        probe_method: "sandboxes.leases.list",
        probe_needs_parent: true,
    },
];

const DATA_PROTOCOLS: &[DropInProtocol] = &[
    DropInProtocol {
        id: "postgres-http-sql",
        pillar: PillarId::Data,
        name: "Managed Postgres + HTTP SQL + Copy-on-Write Branching",
        replaces: "Neon / Supabase Postgres",
        wire_or_sdk: "sylphx.data.sql.query() / POST /v1/sql / POST /resources/{id}/branch",
        endpoint_or_methods: &[
            "data.databases.create",
            "data.databases.list",
            "data.databases.connect",
            "POST /resources/{id}/branch",
            "GET /projects/{id}/preview-envs/branch-dbs",
        ],
        probe_method: "data.databases.list",
        probe_needs_parent: true,
    },
    DropInProtocol {
        id: "upstash-kv",
        pillar: PillarId::Data,
        name: "Upstash-Compatible Redis / KV",
        replaces: "Upstash Redis",
        wire_or_sdk: "sylphx.data.kv.{get,set,incr,scan,zrange}",
        endpoint_or_methods: &["data.kv_namespaces.list", "data.kv_namespaces.create"],
        probe_method: "data.kv_namespaces.list",
        probe_needs_parent: true,
    },
    DropInProtocol {
        id: "s3-storage-and-search",
        pillar: PillarId::Data,
        name: "S3-Compatible Object Storage & Hybrid Search",
        replaces: "Cloudflare R2 / AWS S3 / Algolia / Meilisearch",
        wire_or_sdk: "sylphx.data.storage.{put,get,connect} / sylphx.data.search.query",
        endpoint_or_methods: &[
            "data.buckets.list",
            "data.search_indexes.list",
            "data.buckets.connect",
        ],
        probe_method: "data.buckets.list",
        probe_needs_parent: true,
    },
];

const SECURITY_PROTOCOLS: &[DropInProtocol] = &[
    DropInProtocol {
        id: "oidc-auth",
        pillar: PillarId::Security,
        name: "OIDC / End-User Auth & Organizations",
        replaces: "Clerk / Auth0 / WorkOS",
        wire_or_sdk: "sylphx.security.{users,sessions,organizations,verify}",
        endpoint_or_methods: &[
            "auth.end_users.list",
            "auth.oauth_clients.list",
            "access.whoami",
        ],
        probe_method: "auth.oauth_clients.list",
        probe_needs_parent: true,
    },
    DropInProtocol {
        id: "secrets-and-kms",
        pillar: PillarId::Security,
        name: "Secrets, KMS Keys & Credential Broker",
        replaces: "Doppler / AWS KMS / Vault",
        wire_or_sdk: "sylphx.security.{secrets,keys,broker,connections}",
        endpoint_or_methods: &[
            "access.service_enablements.list",
            "secrets.secrets.list",
            "keys.keys.list",
        ],
        probe_method: "access.service_enablements.list",
        probe_needs_parent: true,
    },
];

const FLOW_PROTOCOLS: &[DropInProtocol] = &[DropInProtocol {
    id: "durable-workflows",
    pillar: PillarId::Flow,
    name: "Code-First Durable Workflows & Standard-Webhooks",
    replaces: "Inngest / Temporal / Trigger.dev",
    wire_or_sdk: "sylphx.flow.defineWorkflow() (sylphx.workflows.invocation.v1 / step.v1)",
    endpoint_or_methods: &[
        "workflows.runs.create",
        "workflows.runs.get",
        "workflows.runs.read_history",
        "workflows.runs.signal",
        "workflows.schedules.list",
    ],
    probe_method: "workflows.workflows.list",
    probe_needs_parent: true,
}];

const COMMS_PROTOCOLS: &[DropInProtocol] = &[DropInProtocol {
    id: "resend-email",
    pillar: PillarId::Comms,
    name: "Resend-Grade Transactional/Batch Email & Notifications",
    replaces: "Resend / Postmark / Knock",
    wire_or_sdk: "sylphx.comms.emails.{send,batch} / sylphx.comms.notifications",
    endpoint_or_methods: &[
        "notify.mail_domains.list",
        "notify.messages.send",
        "notify.mailboxes.list",
    ],
    probe_method: "notify.mail_domains.list",
    probe_needs_parent: true,
}];

const OBSERVE_PROTOCOLS: &[DropInProtocol] = &[
    DropInProtocol {
        id: "sentry-otel-observe",
        pillar: PillarId::Observe,
        name: "Sentry-Grade Errors + OpenTelemetry Traces & Logs",
        replaces: "Sentry / Datadog / Axiom",
        wire_or_sdk: "sylphx.observe.{captureException,captureMessage,traces,logs}",
        endpoint_or_methods: &[
            "observability.error_groups.list",
            "observability.traces.query",
            "observability.log_entries.query",
            "analytics.analytics_events.query",
        ],
        probe_method: "observability.error_groups.list",
        probe_needs_parent: true,
    },
    DropInProtocol {
        id: "openfeature-flags",
        pillar: PillarId::Observe,
        name: "OpenFeature-Compatible Feature Flags",
        replaces: "LaunchDarkly / Statsig / PostHog Flags",
        wire_or_sdk: "sylphx.observe.flags.{OpenFeatureProvider,bind}",
        endpoint_or_methods: &[
            "config.config_flags.list",
            "config.config_flags.evaluate",
            "config.config_flags.snapshot",
        ],
        probe_method: "config.config_flags.list",
        probe_needs_parent: true,
    },
];

const AI_PROTOCOLS: &[DropInProtocol] = &[DropInProtocol {
    id: "openai-ai-gateway",
    pillar: PillarId::Ai,
    name: "OpenAI-Compatible AI Gateway & Managed Agents",
    replaces: "OpenRouter / LiteLLM / OpenAI Assistants",
    wire_or_sdk: "sylphx.ai.{chat,embeddings,models,agents,sessions}",
    endpoint_or_methods: &[
        "ai.ai_models.list",
        "agents.agents.list",
        "agents.agent_sessions.create",
        "POST /v1/chat/completions",
        "POST /v1/embeddings",
    ],
    probe_method: "ai.ai_models.list",
    probe_needs_parent: false,
}];

const MONEY_PROTOCOLS: &[DropInProtocol] = &[DropInProtocol {
    id: "stripe-monetization",
    pillar: PillarId::Money,
    name: "Checkout, Subscriptions, Entitlements & Usage Metering",
    replaces: "Stripe Billing / Polar / Lago / Orb",
    wire_or_sdk: "sylphx.money.{checkout,portal,subscriptions,entitlements,usage,billing}",
    endpoint_or_methods: &[
        "money.checkout_sessions.list",
        "money.usage_meters.list",
        "money.entitlement_grants.check",
        "billing.billing_accounts.get",
    ],
    probe_method: "money.usage_meters.list",
    probe_needs_parent: true,
}];

/// Static metadata for all 8 pillars in canonical order.
pub const PILLAR_SPECS: [PillarSpec; 8] = [
    PillarSpec {
        id: PillarId::Compute,
        title: "Compute",
        sdk_entrypoint: "sylphx.compute",
        summary: "Hosting services, Builds & Artifacts, Releases & Rollouts, Preview environments, Network/Domains, Runners, and MicroVM Sandboxes.",
        services: &["hosting", "build", "artifacts", "release", "network", "runners", "sandboxes"],
        lead_methods: &[
            "release.releases.deploy",
            "release.releases.rollback",
            "hosting.services.list",
            "hosting.previews.create",
            "sandboxes.leases.create",
            "sandboxes.snapshots.create",
            "sandboxes.leases.exec",
        ],
        protocols: COMPUTE_PROTOCOLS,
        agent_tips: &[
            "Use compute_deploy_zero_config to deploy an environment without manual build orchestration.",
            "Use compute_sandbox_fork to snapshot a live lease and boot an isolated microVM clone.",
            "Always save an explicit idempotency_key before calling sandboxes.leases.exec.",
        ],
    },
    PillarSpec {
        id: PillarId::Data,
        title: "Data",
        sdk_entrypoint: "sylphx.data",
        summary: "Managed Postgres & HTTP SQL, Copy-on-Write DB Branching, Upstash-compatible KV, S3-compatible Object Storage, and Hybrid Search.",
        services: &["data"],
        lead_methods: &[
            "data.databases.create",
            "data.databases.list",
            "data.kv_namespaces.list",
            "data.buckets.list",
            "data.search_indexes.list",
        ],
        protocols: DATA_PROTOCOLS,
        agent_tips: &[
            "Use data_database_branch to fork a copy-on-write database branch for migrations or PR previews.",
            "Use data_database_branches_list to inspect active preview/branch databases across a project.",
            "Credential-returning *:connect methods are local API-key only and never exposed remotely.",
        ],
    },
    PillarSpec {
        id: PillarId::Security,
        title: "Security",
        sdk_entrypoint: "sylphx.security",
        summary: "End-user Auth (users, sessions, orgs, OIDC), Access (orgs, projects, envs, API keys, whoami), Secrets, KMS Keys, Credential Broker, and Connections.",
        services: &["auth", "access", "secrets", "keys", "broker", "connections"],
        lead_methods: &[
            "access.whoami",
            "access.projects.create",
            "access.envs.list",
            "auth.end_users.list",
            "secrets.secrets.list",
        ],
        protocols: SECURITY_PROTOCOLS,
        agent_tips: &[
            "Call access_whoami first to resolve org, project, and env resource names.",
            "In local mode without credentials, call project_bootstrap_unclaimed to start immediately.",
            "Remote MCP never exposes secrets:read or secret payloads.",
        ],
    },
    PillarSpec {
        id: PillarId::Flow,
        title: "Flow",
        sdk_entrypoint: "sylphx.flow",
        summary: "Code-first Durable Workflows (defineWorkflow, deterministic replay, human-in-the-loop waits), Schedules, Queues, Standard-Webhooks Events, and Realtime.",
        services: &["workflows", "events", "realtime"],
        lead_methods: &[
            "workflows.workflows.list",
            "workflows.runs.create",
            "workflows.runs.get",
            "workflows.runs.read_history",
            "workflows.runs.signal",
            "workflows.schedules.list",
        ],
        protocols: FLOW_PROTOCOLS,
        agent_tips: &[
            "Use flow_workflow_inspect to fetch a run and its projected replay history in one call.",
            "Workflow handlers speak sylphx.workflows.invocation.v1 and return sylphx.workflows.step.v1 ops.",
        ],
    },
    PillarSpec {
        id: PillarId::Comms,
        title: "Comms",
        sdk_entrypoint: "sylphx.comms",
        summary: "Resend-grade transactional and batch email, multi-channel notifications, broadcasts, inbox items, recipients, and mail domains.",
        services: &["notify"],
        lead_methods: &[
            "notify.mail_domains.list",
            "notify.messages.send",
            "notify.mailboxes.list",
        ],
        protocols: COMMS_PROTOCOLS,
        agent_tips: &[
            "Check notify.mail_domains.list before sending to confirm sender domain verification.",
        ],
    },
    PillarSpec {
        id: PillarId::Observe,
        title: "Observe",
        sdk_entrypoint: "sylphx.observe",
        summary: "Sentry-grade error capture & groups, OpenTelemetry traces & structured logs, product analytics, and OpenFeature-compatible feature flags.",
        services: &["observability", "analytics", "config"],
        lead_methods: &[
            "observability.error_groups.list",
            "observability.traces.query",
            "observability.log_entries.query",
            "analytics.analytics_events.query",
            "config.config_flags.list",
        ],
        protocols: OBSERVE_PROTOCOLS,
        agent_tips: &[
            "Correlate observability.error_groups.list with traces and logs via trace_id.",
            "Inspect config.config_flags.list or config.config_flags.snapshot when debugging rollout behavior.",
        ],
    },
    PillarSpec {
        id: PillarId::Ai,
        title: "AI",
        sdk_entrypoint: "sylphx.ai",
        summary: "OpenAI-compatible AI Gateway (/v1/chat/completions, /v1/embeddings), model catalog, Managed Agents & Sessions, Memory stores, and Knowledge Graphs.",
        services: &["ai", "agents", "knowledge"],
        lead_methods: &[
            "ai.ai_models.list",
            "agents.agents.create",
            "agents.agents.run",
            "agents.agent_sessions.create",
            "agents.agent_sessions.fork",
        ],
        protocols: AI_PROTOCOLS,
        agent_tips: &[
            "Use skill_load with an immutable AgentVersion resource name to load pinned skill instructions.",
            "Use ai.ai_models.list to inspect available gateway models before configuring agents.",
        ],
    },
    PillarSpec {
        id: PillarId::Money,
        title: "Money",
        sdk_entrypoint: "sylphx.money",
        summary: "Merchant monetization (Checkout, Portal, Subscriptions, Credits, Entitlements, Usage Metering, Licences, Storefront) and Platform Billing.",
        services: &["money", "billing", "entitlement"],
        lead_methods: &[
            "money.checkout_sessions.list",
            "money.usage_meters.list",
            "money.entitlement_grants.check",
            "billing.billing_accounts.get",
            "billing.usage_reports.query",
        ],
        protocols: MONEY_PROTOCOLS,
        agent_tips: &[
            "Use billing_billing_accounts_get and billing_usage_reports_query to inspect platform spend.",
            "Use money.entitlement_grants.check to verify subject feature access.",
        ],
    },
];

/// Maps a catalog `method_id` (e.g. `data.databases.create`) to its owning [`PillarId`].
pub fn pillar_for_method(method_id: &str) -> Option<PillarId> {
    let service = method_id.split('.').next()?;
    PILLAR_SPECS
        .iter()
        .find(|spec| spec.services.contains(&service))
        .map(|spec| spec.id)
}

/// All drop-in protocols across all 8 pillars.
pub fn all_drop_in_protocols() -> Vec<&'static DropInProtocol> {
    PILLAR_SPECS
        .iter()
        .flat_map(|spec| spec.protocols.iter())
        .collect()
}

fn read_only_annotations(title: &str) -> Value {
    json!({
        "title": title,
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false
    })
}

fn write_annotations(title: &str) -> Value {
    json!({
        "title": title,
        "readOnlyHint": false,
        "destructiveHint": false,
        "idempotentHint": false,
        "openWorldHint": false
    })
}

/// Curated prompt argument metadata.
struct PromptArgDef {
    name: &'static str,
    description: &'static str,
    required: bool,
}

/// Curated prompt definition.
struct PromptDef {
    name: &'static str,
    title: &'static str,
    pillar: &'static str,
    description: &'static str,
    arguments: &'static [PromptArgDef],
}

const PROMPTS: &[PromptDef] = &[
    PromptDef {
        name: "deploy_zero_config",
        title: "Zero-config deploy & verify",
        pillar: "compute",
        description: "Trigger a zero-config deployment for an environment, verify rollout health, and prepare rollback guidance.",
        arguments: &[
            PromptArgDef {
                name: "parent",
                description: "Target environment resource name (orgs/{org}/projects/{project}/envs/{env}).",
                required: true,
            },
            PromptArgDef {
                name: "commit",
                description: "Optional 40-character git commit SHA to deploy.",
                required: false,
            },
        ],
    },
    PromptDef {
        name: "branch_database_for_preview",
        title: "Branch database for preview/migration",
        pillar: "data",
        description: "Create an isolated copy-on-write database branch, verify it, and outline safe schema testing.",
        arguments: &[
            PromptArgDef {
                name: "database_id",
                description: "Source managed database resource id to branch from.",
                required: true,
            },
            PromptArgDef {
                name: "branch_name",
                description: "Human-readable name for the new database branch.",
                required: true,
            },
            PromptArgDef {
                name: "project_id",
                description: "Optional project id to list existing preview branch databases.",
                required: false,
            },
        ],
    },
    PromptDef {
        name: "fork_sandbox_experiment",
        title: "Fork a running sandbox lease",
        pillar: "compute",
        description: "Capture a disk snapshot of a live sandbox lease and boot an isolated forked microVM for parallel experimentation.",
        arguments: &[
            PromptArgDef {
                name: "parent",
                description: "Target environment resource name (orgs/{org}/projects/{project}/envs/{env}).",
                required: true,
            },
            PromptArgDef {
                name: "source_lease",
                description: "Canonical resource name of the running source lease to fork.",
                required: true,
            },
            PromptArgDef {
                name: "goal",
                description: "Optional experiment goal to execute inside the forked sandbox.",
                required: false,
            },
        ],
    },
    PromptDef {
        name: "inspect_durable_workflow",
        title: "Inspect a durable workflow run",
        pillar: "flow",
        description: "Inspect a durable workflow run and its replay history, diagnosing waits, signals, retries, or failures.",
        arguments: &[PromptArgDef {
            name: "run_name",
            description: "Canonical Run resource name (orgs/{org}/projects/{project}/envs/{env}/workflows/{workflow}/runs/{run}).",
            required: true,
        }],
    },
    PromptDef {
        name: "diagnose_drop_in_protocols",
        title: "Diagnose 8-pillar drop-in protocols",
        pillar: "all",
        description: "Run drop-in protocol diagnostics across all 8 Sylphx pillars and report readiness and remediation steps.",
        arguments: &[
            PromptArgDef {
                name: "parent",
                description: "Target environment resource name (orgs/{org}/projects/{project}/envs/{env}).",
                required: true,
            },
            PromptArgDef {
                name: "pillar",
                description: "Optional single pillar to focus on (compute|data|security|flow|comms|observe|ai|money).",
                required: false,
            },
        ],
    },
    PromptDef {
        name: "audit_security_posture",
        title: "Audit security & access posture",
        pillar: "security",
        description: "Verify caller identity, service enablements, OAuth clients, and secret bindings without exposing secret values.",
        arguments: &[PromptArgDef {
            name: "parent",
            description: "Target environment resource name (orgs/{org}/projects/{project}/envs/{env}).",
            required: true,
        }],
    },
    PromptDef {
        name: "triage_production_incident",
        title: "Triage incident (Observe + Comms)",
        pillar: "observe",
        description: "Correlate error groups, OpenTelemetry traces, structured logs, and feature flags, then draft a status update.",
        arguments: &[
            PromptArgDef {
                name: "parent",
                description: "Target environment resource name (orgs/{org}/projects/{project}/envs/{env}).",
                required: true,
            },
            PromptArgDef {
                name: "service_name",
                description: "Optional service name to filter traces, logs, and error groups.",
                required: false,
            },
        ],
    },
    PromptDef {
        name: "wire_monetization_and_ai",
        title: "Wire AI Gateway & Money metering",
        pillar: "money",
        description: "Inspect available AI Gateway models, usage meters, and entitlement checks to meter an AI feature.",
        arguments: &[
            PromptArgDef {
                name: "parent",
                description: "Target environment resource name (orgs/{org}/projects/{project}/envs/{env}).",
                required: true,
            },
            PromptArgDef {
                name: "feature",
                description: "Optional entitlement feature key to verify.",
                required: false,
            },
        ],
    },
];

impl<T: Transport> Server<T> {
    /// High-level 8-pillar tools exposed alongside core, meta, docs, and knowledge tools.
    pub(crate) fn pillar_tools(&self) -> Vec<Value> {
        let mut tools = vec![
            json!({
                "name": "sylphx_pillars_overview",
                "title": "8-pillar Sylphx overview",
                "description": "List all 8 Sylphx product pillars (compute, data, security, flow, comms, observe, ai, money) in parity with @sylphx/sdk, with live catalog method counts, SDK entrypoints, and drop-in protocol mappings. Works offline without credentials.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pillar": {
                            "type": "string",
                            "enum": ["compute", "data", "security", "flow", "comms", "observe", "ai", "money"],
                            "description": "Optional pillar filter to return detailed methods and protocols for one pillar."
                        }
                    },
                    "additionalProperties": false
                },
                "annotations": read_only_annotations("8-pillar Sylphx overview")
            }),
            json!({
                "name": "sylphx_diagnose_protocols",
                "title": "Diagnose drop-in protocols",
                "description": "Diagnose drop-in protocol readiness across all 8 Sylphx pillars (Zero-Config Deploy, Sandbox Fork, Postgres/HTTP SQL & DB Branching, Upstash KV, S3 Storage, OIDC Auth, Durable Workflows, Resend Email, Sentry/OTel Observe, OpenFeature Flags, OpenAI AI Gateway, Stripe-style Money). Checks catalog availability offline, and runs read-only live environment probes when `parent` and credentials are supplied.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "parent": {
                            "type": "string",
                            "description": "Optional environment resource name (orgs/{org}/projects/{project}/envs/{env}) to run live read-only probes against."
                        },
                        "pillars": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": ["compute", "data", "security", "flow", "comms", "observe", "ai", "money"]
                            },
                            "description": "Optional subset of pillars to diagnose; defaults to all 8."
                        }
                    },
                    "additionalProperties": false
                },
                "annotations": read_only_annotations("Diagnose drop-in protocols")
            }),
            json!({
                "name": "data_database_branches_list",
                "title": "List database branches",
                "description": "List active preview and copy-on-write database branches across a Sylphx project (GET /projects/{project_id}/preview-envs/branch-dbs).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "project_id": {
                            "type": "string",
                            "description": "The project identifier whose branch databases to list."
                        }
                    },
                    "required": ["project_id"],
                    "additionalProperties": false
                },
                "annotations": read_only_annotations("List database branches")
            }),
            json!({
                "name": "flow_workflow_inspect",
                "title": "Inspect durable workflow run",
                "description": "Inspect a durable workflow Run and its projected replay history in one call (workflows.runs.get + workflows.runs.read_history), annotated with sylphx.workflows.invocation.v1 / step.v1 protocol metadata.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": {
                            "type": "string",
                            "description": "Canonical Run resource name (orgs/{org}/projects/{project}/envs/{env}/workflows/{workflow}/runs/{run})."
                        },
                        "history_page_size": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 1000,
                            "description": "Maximum history events to return (default 50, max 1000)."
                        },
                        "history_page_token": {
                            "type": "string",
                            "description": "Optional pagination token from a previous flow_workflow_inspect call."
                        }
                    },
                    "required": ["name"],
                    "additionalProperties": false
                },
                "annotations": read_only_annotations("Inspect durable workflow run")
            }),
        ];

        if self.mode == Mode::Local {
            tools.extend([
                json!({
                    "name": "compute_deploy_zero_config",
                    "title": "Zero-config deploy",
                    "description": "Trigger a zero-config deployment for a Sylphx environment via release.releases.deploy (waiting up to 30s for the Release operation to settle). Omit `commit` to reuse live members or the newest recorded commit.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "parent": {
                                "type": "string",
                                "description": "Environment resource name (orgs/{org}/projects/{project}/envs/{env})."
                            },
                            "commit": {
                                "type": "string",
                                "description": "Optional full 40-character git commit SHA to deploy."
                            }
                        },
                        "required": ["parent"],
                        "additionalProperties": false
                    },
                    "annotations": write_annotations("Zero-config deploy")
                }),
                json!({
                    "name": "compute_sandbox_fork",
                    "title": "Fork a running sandbox",
                    "description": "Fork a running sandbox lease into a new isolated microVM: captures a disk snapshot via sandboxes.snapshots.create and boots a fresh lease from `source_snapshot` via sandboxes.leases.create.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "parent": {
                                "type": "string",
                                "description": "Environment resource name (orgs/{org}/projects/{project}/envs/{env})."
                            },
                            "source_lease": {
                                "type": "string",
                                "description": "Canonical resource name of the running Lease to fork."
                            },
                            "snapshot_id": {
                                "type": "string",
                                "description": "Optional id for the intermediate disk snapshot."
                            },
                            "lease_id": {
                                "type": "string",
                                "description": "Optional id for the forked lease."
                            },
                            "shape": {
                                "type": "string",
                                "description": "Optional sandbox shape override for the forked lease."
                            },
                            "ttl": {
                                "type": "string",
                                "description": "Optional liveness TTL duration (e.g. `600s`)."
                            },
                            "skip_wait_ready": {
                                "type": "boolean",
                                "description": "Return once GRANTED instead of waiting for READY."
                            }
                        },
                        "required": ["parent", "source_lease"],
                        "additionalProperties": false
                    },
                    "annotations": write_annotations("Fork a running sandbox")
                }),
                json!({
                    "name": "data_database_branch",
                    "title": "Branch a managed database",
                    "description": "Create a copy-on-write branch of a managed Sylphx database (POST /resources/{database_id}/branch) for safe migrations, agent experiments, or preview environments.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "database_id": {
                                "type": "string",
                                "description": "The source managed database resource id."
                            },
                            "name": {
                                "type": "string",
                                "description": "Optional human-readable branch name."
                            },
                            "env": {
                                "type": "string",
                                "description": "Optional target environment slug."
                            },
                            "fast": {
                                "type": "boolean",
                                "description": "Request fast copy-on-write branching when available."
                            },
                            "source_environment_id": {
                                "type": "string",
                                "description": "Optional source environment id."
                            },
                            "target_environment_id": {
                                "type": "string",
                                "description": "Optional target environment id."
                            }
                        },
                        "required": ["database_id"],
                        "additionalProperties": false
                    },
                    "annotations": write_annotations("Branch a managed database")
                }),
            ]);
        }

        tools
    }

    /// Dispatches one of the 8-pillar high-level tools.
    pub(crate) async fn call_pillar_tool(&self, name: &str, args: &Map<String, Value>) -> Value {
        match name {
            "sylphx_pillars_overview" => self.call_pillars_overview(args),
            "sylphx_diagnose_protocols" => self.call_diagnose_protocols(args).await,
            "data_database_branches_list" => self.call_database_branches_list(args).await,
            "flow_workflow_inspect" => self.call_flow_workflow_inspect(args).await,
            "compute_deploy_zero_config" => self.call_compute_deploy_zero_config(args).await,
            "compute_sandbox_fork" => self.call_compute_sandbox_fork(args).await,
            "data_database_branch" => self.call_data_database_branch(args).await,
            other => tool_error(&format!("unknown pillar tool: {other}")),
        }
    }

    /// Builds the structured summary JSON for a single pillar against the live catalog.
    pub(crate) fn pillar_summary(&self, id: PillarId, include_methods: bool) -> Value {
        let spec = id.spec();
        let mut served_count = 0usize;
        let mut unserved_count = 0usize;
        let mut visible_methods = Vec::new();
        for entry in &self.shared.catalog {
            let method_id = entry["method_id"].as_str().unwrap_or_default();
            if pillar_for_method(method_id) != Some(id) {
                continue;
            }
            if is_served(entry) {
                served_count += 1;
            } else {
                unserved_count += 1;
            }
            if self.visible(entry) && include_methods {
                visible_methods.push(json!({
                    "method_id": method_id,
                    "tool": entry["tool"],
                    "effect": entry["effect"],
                    "long_running": entry["long_running"],
                }));
            }
        }
        let protocols: Vec<Value> = spec
            .protocols
            .iter()
            .map(|p| {
                json!({
                    "id": p.id,
                    "name": p.name,
                    "replaces": p.replaces,
                    "wire_or_sdk": p.wire_or_sdk,
                    "endpoint_or_methods": p.endpoint_or_methods,
                    "probe_method": p.probe_method,
                })
            })
            .collect();
        let mut out = json!({
            "id": spec.id.as_str(),
            "title": spec.title,
            "sdk_entrypoint": spec.sdk_entrypoint,
            "summary": spec.summary,
            "services": spec.services,
            "lead_methods": spec.lead_methods,
            "protocols": protocols,
            "agent_tips": spec.agent_tips,
            "catalog_stats": {
                "served": served_count,
                "unserved": unserved_count,
                "mode": match self.mode {
                    Mode::Local => "local",
                    Mode::RemoteReadOnly => "remote_read_only",
                }
            }
        });
        if include_methods {
            out["visible_methods"] = Value::Array(visible_methods);
        }
        out
    }

    fn call_pillars_overview(&self, args: &Map<String, Value>) -> Value {
        if args.keys().any(|k| k != "pillar") {
            return tool_error("sylphx_pillars_overview only accepts optional `pillar`");
        }
        if let Some(raw) = args.get("pillar") {
            let Some(name) = raw.as_str() else {
                return tool_error("`pillar` must be a string");
            };
            let Some(id) = PillarId::parse(name) else {
                return tool_error(&format!(
                    "unknown pillar `{name}`; expected one of: compute, data, security, flow, comms, observe, ai, money"
                ));
            };
            return tool_ok(self.pillar_summary(id, true));
        }
        let pillars: Vec<Value> = PillarId::ALL
            .iter()
            .map(|id| self.pillar_summary(*id, false))
            .collect();
        tool_ok(json!({
            "sdk": "@sylphx/sdk",
            "pillar_count": pillars.len(),
            "pillars": pillars,
        }))
    }

    async fn call_diagnose_protocols(&self, args: &Map<String, Value>) -> Value {
        if args.keys().any(|k| k != "parent" && k != "pillars") {
            return tool_error(
                "sylphx_diagnose_protocols only accepts optional `parent` and `pillars`",
            );
        }
        let parent = match args.get("parent") {
            None | Some(Value::Null) => None,
            Some(v) => {
                let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return tool_error("`parent` must be a non-empty environment resource path");
                };
                if !is_valid_env_parent(s) {
                    return tool_error(
                        "`parent` must have the form orgs/{org}/projects/{project}/envs/{env}",
                    );
                }
                Some(s.to_string())
            }
        };
        let selected_pillars: Vec<PillarId> = match args.get("pillars") {
            None | Some(Value::Null) => PillarId::ALL.to_vec(),
            Some(v) => {
                let Some(arr) = v.as_array() else {
                    return tool_error("`pillars` must be an array of pillar names");
                };
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    let Some(s) = item.as_str() else {
                        return tool_error("every entry in `pillars` must be a string");
                    };
                    let Some(id) = PillarId::parse(s) else {
                        return tool_error(&format!(
                            "unknown pillar `{s}`; expected one of: compute, data, security, flow, comms, observe, ai, money"
                        ));
                    };
                    if !out.contains(&id) {
                        out.push(id);
                    }
                }
                if out.is_empty() {
                    PillarId::ALL.to_vec()
                } else {
                    out
                }
            }
        };

        let mut checks = Vec::new();
        let mut ready_count = 0usize;
        let mut live_probed = 0usize;

        for pillar_id in &selected_pillars {
            for proto in pillar_id.spec().protocols {
                let catalog_entry = self
                    .shared
                    .catalog
                    .iter()
                    .find(|e| e["method_id"] == proto.probe_method);
                let served = catalog_entry.is_some_and(is_served);
                let callable_in_mode = catalog_entry.is_some_and(|e| {
                    is_served(e) && (self.mode == Mode::Local || remote_callable(e))
                });

                let mut status = if callable_in_mode {
                    "catalog_ready"
                } else if served {
                    "local_only"
                } else {
                    "unserved"
                };
                let mut live_detail: Option<Value> = None;

                if callable_in_mode {
                    if let Some(client) = &self.client {
                        let should_probe = !proto.probe_needs_parent || parent.is_some();
                        if should_probe {
                            live_probed += 1;
                            let probe_args = if proto.probe_needs_parent {
                                json!({ "parent": parent.as_deref().unwrap_or_default(), "page_size": 1 })
                            } else {
                                json!({ "page_size": 1 })
                            };
                            match client.invoke(proto.probe_method, probe_args).await {
                                Ok(v) => {
                                    status = "live_ok";
                                    live_detail = Some(json!({ "ok": true, "sample": v }));
                                }
                                Err(err) => {
                                    status = "live_error";
                                    live_detail = Some(json!({
                                        "ok": false,
                                        "error": err.to_string(),
                                    }));
                                }
                            }
                        }
                    }
                }

                if matches!(status, "catalog_ready" | "live_ok") {
                    ready_count += 1;
                }

                checks.push(json!({
                    "protocol_id": proto.id,
                    "pillar": proto.pillar.as_str(),
                    "name": proto.name,
                    "replaces": proto.replaces,
                    "wire_or_sdk": proto.wire_or_sdk,
                    "probe_method": proto.probe_method,
                    "catalog_served": served,
                    "status": status,
                    "live_probe": live_detail,
                }));
            }
        }

        let mode_str = match self.mode {
            Mode::Local => "local",
            Mode::RemoteReadOnly => "remote_read_only",
        };
        let live_enabled = self.client.is_some() && parent.is_some();
        tool_ok(json!({
            "mode": mode_str,
            "parent": parent,
            "credentials_configured": self.client.is_some(),
            "live_probes_executed": live_probed,
            "summary": {
                "total_protocols": checks.len(),
                "ready": ready_count,
                "hint": if live_enabled {
                    "Live read-only probes executed against the target environment."
                } else if self.client.is_none() {
                    "Offline catalog diagnostics only; configure SYLPHX_API_KEY and pass `parent` for live probes."
                } else {
                    "Pass `parent` (orgs/{org}/projects/{project}/envs/{env}) to execute live environment probes."
                }
            },
            "protocols": checks,
        }))
    }

    async fn call_compute_deploy_zero_config(&self, args: &Map<String, Value>) -> Value {
        if self.mode != Mode::Local {
            return tool_error(
                "compute_deploy_zero_config changes deployments: not available in remote read-only mode",
            );
        }
        if args.keys().any(|k| k != "parent" && k != "commit") {
            return tool_error(
                "compute_deploy_zero_config only accepts `parent` and optional `commit`",
            );
        }
        let Some(parent) = args
            .get("parent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_env_parent(s))
        else {
            return tool_error(
                "`parent` is required and must be orgs/{org}/projects/{project}/envs/{env}",
            );
        };
        let mut req = Map::new();
        req.insert("parent".into(), json!(parent));
        if let Some(commit) = args.get("commit") {
            let Some(s) = commit.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return tool_error("`commit` must be a non-empty commit SHA string");
            };
            req.insert("commit".into(), json!(s));
        }
        self.call_method("release.releases.deploy", Value::Object(req), false)
            .await
    }

    async fn call_compute_sandbox_fork(&self, args: &Map<String, Value>) -> Value {
        if self.mode != Mode::Local {
            return tool_error(
                "compute_sandbox_fork creates snapshots and leases: not available in remote read-only mode",
            );
        }
        const ALLOWED: &[&str] = &[
            "parent",
            "source_lease",
            "snapshot_id",
            "lease_id",
            "shape",
            "ttl",
            "skip_wait_ready",
        ];
        if args.keys().any(|k| !ALLOWED.contains(&k.as_str())) {
            return tool_error("compute_sandbox_fork received an unknown argument");
        }
        let Some(parent) = args
            .get("parent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| is_valid_env_parent(s))
        else {
            return tool_error(
                "`parent` is required and must be orgs/{org}/projects/{project}/envs/{env}",
            );
        };
        let Some(source_lease) = args
            .get("source_lease")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_error("`source_lease` is required");
        };

        let mut snap_req = json!({
            "parent": parent,
            "snapshot": {
                "spec": {
                    "source_lease": source_lease,
                }
            }
        });
        if let Some(id) = args
            .get("snapshot_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            snap_req["snapshot_id"] = json!(id);
        }

        let snap_res = self
            .call_method("sandboxes.snapshots.create", snap_req, false)
            .await;
        if snap_res["isError"] == true {
            return snap_res;
        }
        let snapshot = snap_res["structuredContent"].clone();
        let Some(snapshot_name) = snapshot["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
        else {
            return tool_error(
                "sandboxes.snapshots.create succeeded without returning a snapshot `name`",
            );
        };

        let mut lease_spec = Map::new();
        lease_spec.insert("source_snapshot".into(), json!(snapshot_name));
        if let Some(shape) = args
            .get("shape")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lease_spec.insert("shape".into(), json!(shape));
        }
        if let Some(ttl) = args
            .get("ttl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lease_spec.insert("ttl".into(), json!(ttl));
        }

        let mut lease_req = json!({
            "parent": parent,
            "lease": {
                "spec": Value::Object(lease_spec),
            }
        });
        if let Some(id) = args
            .get("lease_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            lease_req["lease_id"] = json!(id);
        }
        if let Some(skip) = args.get("skip_wait_ready").and_then(Value::as_bool) {
            lease_req["skip_wait_ready"] = json!(skip);
        }

        let lease_res = self
            .call_method("sandboxes.leases.create", lease_req, false)
            .await;
        if lease_res["isError"] == true {
            return lease_res;
        }
        tool_ok(json!({
            "forked_from": source_lease,
            "snapshot": snapshot,
            "lease": lease_res["structuredContent"],
        }))
    }

    async fn call_data_database_branch(&self, args: &Map<String, Value>) -> Value {
        if self.mode != Mode::Local {
            return tool_error(
                "data_database_branch creates a database branch: not available in remote read-only mode",
            );
        }
        const ALLOWED: &[&str] = &[
            "database_id",
            "name",
            "env",
            "fast",
            "source_environment_id",
            "target_environment_id",
        ];
        if args.keys().any(|k| !ALLOWED.contains(&k.as_str())) {
            return tool_error("data_database_branch received an unknown argument");
        }
        let Some(db_id) = args
            .get("database_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('/'))
        else {
            return tool_error("`database_id` must be a non-empty database id without `/`");
        };
        let Some(client) = &self.client else {
            return tool_error(
                "no Sylphx credentials: set SYLPHX_API_KEY (an Access key) or run `sylphx login`, then restart the server",
            );
        };
        let mut body = Map::new();
        if let Some(v) = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("name".into(), json!(v));
        }
        if let Some(v) = args
            .get("env")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("env".into(), json!(v));
        }
        if let Some(v) = args.get("fast").and_then(Value::as_bool) {
            body.insert("fast".into(), json!(v));
        }
        if let Some(v) = args
            .get("source_environment_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("sourceEnvironmentId".into(), json!(v));
        }
        if let Some(v) = args
            .get("target_environment_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            body.insert("targetEnvironmentId".into(), json!(v));
        }

        match client
            .call::<Value>(HttpRequest {
                method: "POST",
                path: format!("/resources/{db_id}/branch"),
                query: vec![],
                body: Some(Value::Object(body)),
                mutation: true,
                origin: None,
                effect_ids: false,
            })
            .await
        {
            Ok(v) => tool_ok(v),
            Err(e) => error_result(e),
        }
    }

    async fn call_database_branches_list(&self, args: &Map<String, Value>) -> Value {
        if args.keys().any(|k| k != "project_id") {
            return tool_error("data_database_branches_list only accepts `project_id`");
        }
        let Some(project_id) = args
            .get("project_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.contains('/'))
        else {
            return tool_error("`project_id` must be a non-empty project id without `/`");
        };
        let Some(client) = &self.client else {
            return tool_error(
                "no Sylphx credentials: set SYLPHX_API_KEY (an Access key) or run `sylphx login`, then restart the server",
            );
        };
        match client
            .call::<Value>(HttpRequest {
                method: "GET",
                path: format!("/projects/{project_id}/preview-envs/branch-dbs"),
                query: vec![],
                body: None,
                mutation: false,
                origin: None,
                effect_ids: false,
            })
            .await
        {
            Ok(v) => tool_ok(v),
            Err(e) => error_result(e),
        }
    }

    async fn call_flow_workflow_inspect(&self, args: &Map<String, Value>) -> Value {
        const ALLOWED: &[&str] = &["name", "history_page_size", "history_page_token"];
        if args.keys().any(|k| !ALLOWED.contains(&k.as_str())) {
            return tool_error("flow_workflow_inspect received an unknown argument");
        }
        let Some(name) = args
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return tool_error(
                "`name` is required (orgs/{org}/projects/{project}/envs/{env}/workflows/{workflow}/runs/{run})",
            );
        };
        let page_size = args
            .get("history_page_size")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 1000);

        let run_res = self
            .call_method("workflows.runs.get", json!({ "name": name }), false)
            .await;
        if run_res["isError"] == true {
            return run_res;
        }

        let mut hist_args = json!({
            "name": name,
            "page_size": page_size,
        });
        if let Some(tok) = args
            .get("history_page_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            hist_args["page_token"] = json!(tok);
        }
        let hist_res = self
            .call_method("workflows.runs.read_history", hist_args, false)
            .await;
        if hist_res["isError"] == true {
            return hist_res;
        }

        let run = run_res["structuredContent"].clone();
        let history = hist_res["structuredContent"].clone();
        let event_count = history["events"].as_array().map_or(0, Vec::len);
        let next_page_token = history
            .get("next_page_token")
            .cloned()
            .unwrap_or(Value::Null);

        tool_ok(json!({
            "run": run,
            "history": history,
            "summary": {
                "event_count": event_count,
                "next_page_token": next_page_token,
                "protocol": {
                    "invocation_schema": "sylphx.workflows.invocation.v1",
                    "step_schema": "sylphx.workflows.step.v1"
                }
            }
        }))
    }

    /// Static MCP resources returned by `resources/list`.
    pub fn resources(&self) -> Vec<Value> {
        let mut out = vec![
            json!({
                "uri": "sylphx://pillars",
                "name": "sylphx-pillars",
                "title": "Sylphx 8-Pillar Platform Map",
                "description": "Complete 8-pillar @sylphx/sdk parity overview with live catalog stats and drop-in protocols.",
                "mimeType": "application/json"
            }),
            json!({
                "uri": "sylphx://protocols/drop-in",
                "name": "sylphx-drop-in-protocols",
                "title": "Sylphx Drop-In Protocol Matrix",
                "description": "Drop-in protocol compatibility matrix across all 8 pillars (Postgres/SQL, Upstash KV, S3, OIDC, Durable Workflows, Resend, Sentry/OTel, OpenFeature, OpenAI, Stripe-style Money).",
                "mimeType": "application/json"
            }),
        ];
        for id in PillarId::ALL {
            let spec = id.spec();
            out.push(json!({
                "uri": format!("sylphx://pillars/{}", id.as_str()),
                "name": format!("sylphx-pillar-{}", id.as_str()),
                "title": format!("Sylphx {} Pillar ({})", spec.title, spec.sdk_entrypoint),
                "description": spec.summary,
                "mimeType": "application/json"
            }));
        }
        out
    }

    /// MCP resource templates returned by `resources/templates/list`.
    pub fn resource_templates(&self) -> Vec<Value> {
        vec![
            json!({
                "uriTemplate": "sylphx://pillars/{pillar}",
                "name": "sylphx-pillar-detail",
                "title": "Sylphx Pillar Detail",
                "description": "Detailed SDK surface, drop-in protocols, and visible catalog methods for one of the 8 pillars (compute, data, security, flow, comms, observe, ai, money).",
                "mimeType": "application/json"
            }),
            json!({
                "uriTemplate": "sylphx://catalog/{method_id}",
                "name": "sylphx-catalog-method",
                "title": "Sylphx Catalog Method Schema",
                "description": "Full input schema, effect, permission, and description for any visible Sylphx API method (e.g. sylphx://catalog/release.releases.deploy).",
                "mimeType": "application/json"
            }),
        ]
    }

    /// Reads one MCP resource URI (`resources/read`).
    pub fn read_resource(&self, uri: &str) -> Result<Value, (i64, String)> {
        let payload = if uri == "sylphx://pillars" {
            let pillars: Vec<Value> = PillarId::ALL
                .iter()
                .map(|id| self.pillar_summary(*id, false))
                .collect();
            json!({
                "sdk": "@sylphx/sdk",
                "pillar_count": pillars.len(),
                "pillars": pillars,
            })
        } else if uri == "sylphx://protocols/drop-in" {
            let protocols: Vec<Value> = all_drop_in_protocols()
                .into_iter()
                .map(|p| {
                    let served = self
                        .shared
                        .catalog
                        .iter()
                        .find(|e| e["method_id"] == p.probe_method)
                        .is_some_and(is_served);
                    json!({
                        "id": p.id,
                        "pillar": p.pillar.as_str(),
                        "name": p.name,
                        "replaces": p.replaces,
                        "wire_or_sdk": p.wire_or_sdk,
                        "endpoint_or_methods": p.endpoint_or_methods,
                        "probe_method": p.probe_method,
                        "catalog_served": served,
                    })
                })
                .collect();
            json!({
                "protocol_count": protocols.len(),
                "protocols": protocols,
            })
        } else if let Some(pillar_str) = uri.strip_prefix("sylphx://pillars/") {
            let Some(id) = PillarId::parse(pillar_str) else {
                return Err((-32002, format!("unknown pillar resource: {uri}")));
            };
            self.pillar_summary(id, true)
        } else if let Some(method_id) = uri.strip_prefix("sylphx://catalog/") {
            let Some(entry) = self.entry(method_id) else {
                return Err((-32002, format!("catalog method not visible: {uri}")));
            };
            entry.clone()
        } else {
            return Err((-32002, format!("resource not found: {uri}")));
        };

        let text = serde_json::to_string_pretty(&payload).unwrap_or_default();
        Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": text,
            }]
        }))
    }

    /// Curated MCP prompts returned by `prompts/list`.
    pub fn prompts(&self) -> Vec<Value> {
        PROMPTS
            .iter()
            .map(|p| {
                let arguments: Vec<Value> = p
                    .arguments
                    .iter()
                    .map(|a| {
                        json!({
                            "name": a.name,
                            "description": a.description,
                            "required": a.required,
                        })
                    })
                    .collect();
                json!({
                    "name": p.name,
                    "title": p.title,
                    "description": format!("[{}] {}", p.pillar, p.description),
                    "arguments": arguments,
                })
            })
            .collect()
    }

    /// Renders one MCP prompt (`prompts/get`).
    pub fn get_prompt(
        &self,
        name: &str,
        args: &Map<String, Value>,
    ) -> Result<Value, (i64, String)> {
        let Some(def) = PROMPTS.iter().find(|p| p.name == name) else {
            return Err((-32602, format!("unknown prompt: {name}")));
        };
        for arg in def.arguments {
            if arg.required {
                let present = args
                    .get(arg.name)
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty());
                if !present {
                    return Err((
                        -32602,
                        format!("prompt `{name}` requires non-empty argument `{}`", arg.name),
                    ));
                }
            }
        }
        let get = |k: &str| {
            args.get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        };

        let text = match name {
            "deploy_zero_config" => {
                let parent = get("parent").unwrap_or_default();
                let commit_line = match get("commit") {
                    Some(c) => format!(" for commit `{c}`"),
                    None => " using the latest built release members".into(),
                };
                format!(
                    "Perform a zero-config deployment to `{parent}`{commit_line}.\n\
                     1. Call `access_whoami` if you need to confirm identity.\n\
                     2. Call `compute_deploy_zero_config` with `parent: \"{parent}\"`{}.\n\
                     3. Inspect the returned Release and rollout status; if `commit_not_fully_built` is returned, check `build_builds_get` / `build_logs_read`.\n\
                     4. Summarize live URLs, rollout state, and the exact `release.releases.rollback` command if rollback is needed.",
                    get("commit")
                        .map(|c| format!(" and `commit: \"{c}\"`"))
                        .unwrap_or_default()
                )
            }
            "branch_database_for_preview" => {
                let db_id = get("database_id").unwrap_or_default();
                let branch_name = get("branch_name").unwrap_or_default();
                let list_step = match get("project_id") {
                    Some(pid) => format!("1. Call `data_database_branches_list` with `project_id: \"{pid}\"` to inspect existing branches.\n"),
                    None => String::new(),
                };
                format!(
                    "Create an isolated copy-on-write database branch `{branch_name}` from database `{db_id}`.\n\
                     {list_step}\
                     2. Call `data_database_branch` with `database_id: \"{db_id}\"`, `name: \"{branch_name}\"`, and `fast: true`.\n\
                     3. Report the new branch id, status, and safe migration/teardown steps without exposing credentials."
                )
            }
            "fork_sandbox_experiment" => {
                let parent = get("parent").unwrap_or_default();
                let source_lease = get("source_lease").unwrap_or_default();
                let goal = get("goal").unwrap_or("run an isolated verification experiment");
                format!(
                    "Fork running sandbox lease `{source_lease}` in `{parent}` to {goal}.\n\
                     1. Call `compute_sandbox_fork` with `parent: \"{parent}\"` and `source_lease: \"{source_lease}\"`.\n\
                     2. Save an explicit `idempotency_key` before running any command with `sandboxes.leases.exec` on the forked lease.\n\
                     3. Report the snapshot name, forked lease name, and experiment results."
                )
            }
            "inspect_durable_workflow" => {
                let run_name = get("run_name").unwrap_or_default();
                format!(
                    "Inspect durable workflow run `{run_name}`.\n\
                     1. Call `flow_workflow_inspect` with `name: \"{run_name}\"`.\n\
                     2. Examine the run state, step sequence (`sylphx.workflows.invocation.v1` / `sylphx.workflows.step.v1`), any active `sleep` or `wait` signals, and any failed step outputs.\n\
                     3. Recommend next action (`workflows_signal`, retry, or `workflows_cancel` with `confirm: true`)."
                )
            }
            "diagnose_drop_in_protocols" => {
                let parent = get("parent").unwrap_or_default();
                let filter = match get("pillar") {
                    Some(p) => format!(" and `pillars: [\"{p}\"]`"),
                    None => String::new(),
                };
                format!(
                    "Run drop-in protocol diagnostics for `{parent}`.\n\
                     1. Call `sylphx_diagnose_protocols` with `parent: \"{parent}\"`{filter}.\n\
                     2. Read `sylphx://protocols/drop-in` if you need the full compatibility matrix.\n\
                     3. Report which protocols are `live_ok`, `catalog_ready`, `local_only`, or `live_error`, with concrete remediation steps."
                )
            }
            "audit_security_posture" => {
                let parent = get("parent").unwrap_or_default();
                format!(
                    "Audit the security posture of `{parent}` without reading or printing any secret values.\n\
                     1. Call `access_whoami` to verify caller scope.\n\
                     2. Call `sylphx_diagnose_protocols` with `parent: \"{parent}\"` and `pillars: [\"security\"]`.\n\
                     3. Use `sylphx_call` with `access.service_enablements.list` and `auth.oauth_clients.list` for `{parent}`.\n\
                     4. Summarize enabled services, OAuth clients, and recommended hardening."
                )
            }
            "triage_production_incident" => {
                let parent = get("parent").unwrap_or_default();
                let svc = get("service_name")
                    .map(|s| format!(" focusing on service `{s}`"))
                    .unwrap_or_default();
                format!(
                    "Triage a production incident in `{parent}`{svc}.\n\
                     1. Query `observability_log_entries_query` and `observability_traces_query` for `{parent}`.\n\
                     2. Use `sylphx_call` with `observability.error_groups.list` and `config.config_flags.list` to correlate recent errors with feature flags.\n\
                     3. Check `notify.mail_domains.list` if customer communication via Comms is needed, and draft a concise incident update."
                )
            }
            "wire_monetization_and_ai" => {
                let parent = get("parent").unwrap_or_default();
                let feature = get("feature").unwrap_or("ai_credits");
                format!(
                    "Wire AI Gateway inference with Money usage metering and entitlement checks in `{parent}` for feature `{feature}`.\n\
                     1. Call `sylphx_diagnose_protocols` with `parent: \"{parent}\"` and `pillars: [\"ai\", \"money\"]`.\n\
                     2. Inspect available models (`ai.ai_models.list`), usage meters (`money.usage_meters.list`), and billing account (`billing_billing_accounts_get`).\n\
                     3. Produce a minimal `@sylphx/sdk` snippet using `sylphx.ai.chat(...)`, `sylphx.money.entitlements.check(...)`, and `sylphx.money.usage.record(...)`."
                )
            }
            _ => unreachable!("prompt already validated above"),
        };

        Ok(json!({
            "description": def.description,
            "messages": [{
                "role": "user",
                "content": {
                    "type": "text",
                    "text": text
                }
            }]
        }))
    }
}

/// Validates canonical `orgs/{org}/projects/{project}/envs/{env}` paths.
fn is_valid_env_parent(s: &str) -> bool {
    let parts: Vec<&str> = s.split('/').collect();
    matches!(
        parts.as_slice(),
        ["orgs", org, "projects", project, "envs", env]
            if !org.is_empty() && !project.is_empty() && !env.is_empty()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_eight_pillars_parse_and_round_trip() {
        assert_eq!(PillarId::ALL.len(), 8);
        for id in PillarId::ALL {
            assert_eq!(PillarId::parse(id.as_str()), Some(id));
            assert_eq!(PillarId::parse(&id.as_str().to_uppercase()), Some(id));
            assert_eq!(id.spec().id, id);
            assert!(!id.spec().protocols.is_empty());
            assert!(!id.spec().services.is_empty());
        }
        assert_eq!(PillarId::parse("unknown"), None);
    }

    #[test]
    fn pillar_for_method_maps_all_eight_pillars() {
        assert_eq!(
            pillar_for_method("release.releases.deploy"),
            Some(PillarId::Compute)
        );
        assert_eq!(
            pillar_for_method("sandboxes.leases.create"),
            Some(PillarId::Compute)
        );
        assert_eq!(
            pillar_for_method("data.databases.create"),
            Some(PillarId::Data)
        );
        assert_eq!(pillar_for_method("access.whoami"), Some(PillarId::Security));
        assert_eq!(
            pillar_for_method("auth.end_users.list"),
            Some(PillarId::Security)
        );
        assert_eq!(
            pillar_for_method("workflows.runs.get"),
            Some(PillarId::Flow)
        );
        assert_eq!(
            pillar_for_method("notify.mail_domains.list"),
            Some(PillarId::Comms)
        );
        assert_eq!(
            pillar_for_method("observability.traces.query"),
            Some(PillarId::Observe)
        );
        assert_eq!(
            pillar_for_method("config.config_flags.list"),
            Some(PillarId::Observe)
        );
        assert_eq!(pillar_for_method("ai.ai_models.list"), Some(PillarId::Ai));
        assert_eq!(
            pillar_for_method("agents.agents.create"),
            Some(PillarId::Ai)
        );
        assert_eq!(
            pillar_for_method("money.usage_meters.list"),
            Some(PillarId::Money)
        );
        assert_eq!(
            pillar_for_method("billing.billing_accounts.get"),
            Some(PillarId::Money)
        );
    }

    #[test]
    fn env_parent_validation_matches_canonical_pattern() {
        assert!(is_valid_env_parent("orgs/o/projects/p/envs/e"));
        assert!(!is_valid_env_parent("orgs/o/projects/p"));
        assert!(!is_valid_env_parent("orgs//projects/p/envs/e"));
        assert!(!is_valid_env_parent("not-an-env"));
    }
}
