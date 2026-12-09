//! The Sylphx MCP server (docs/specs/one-platform/resource-api-and-clients.md §8.5).
//!
//! Tools come from the generated manifest (`generated/tools.json`, emitted by
//! `sylphx-gen` from the one schema):
//!
//! - **core tools**, one per method marked `mcp = CORE` (`access_whoami`,
//!   `data_databases_create`, …), each with its request's input schema;
//! - **three meta tools** that reach every other method without flooding the
//!   context: `sylphx_search_methods`, `sylphx_describe_method`, and
//!   `sylphx_call`;
//! - **two docs tools**, `docs_search` and `docs_read`, when the server is
//!   given a docs index (`SYLPHX_DOCS_INDEX`): Markdown indexed by heading in
//!   a Sylphx Data search index, read through the Search API ([`docs`]);
//! - **agent-native tools**, `knowledge_search` over the generated Knowledge
//!   recall contract and `skill_load` over one immutable AgentVersion. They
//!   preserve the catalog's served flags and the remote read-only boundary.
//!
//! Every call goes through the generated Rust SDK's one dynamic entry point
//! ([`sylphx::Client::invoke`]); destructive methods require `confirm: true`.
//! [`Server::handle`] is transport-agnostic (one JSON-RPC message in, at most
//! one out): the Resource API front mounts it for the remote server at
//! `https://api.sylphx.com/mcp`. Over stdio (`sylphx mcp`, `npx @sylphx/mcp`)
//! the protocol is rmcp's, the official Rust MCP SDK, through
//! `sylphx-mcp-kit` ([`serve_stdio`], feature `stdio`), the same stack as
//! our other MCP servers.

use std::sync::{Arc, OnceLock};

use serde_json::{json, Map, Value};
use sylphx::{Client, Error, HttpRequest, Transport};

pub mod docs;
mod knowledge;
pub mod pillars;
#[cfg(feature = "stdio")]
mod stdio;
#[cfg(feature = "stdio")]
pub use stdio::{serve_stdio, serve_transport, setup, SetupOptions};

/// The generated tool manifest.
pub const MANIFEST: &str = include_str!("../generated/tools.json");

/// MCP protocol revisions this server speaks, newest first.
pub const PROTOCOL_VERSIONS: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

const INSTRUCTIONS: &str = "Sylphx is one 8-pillar API (compute, data, security, flow, comms, \
observe, ai, money) in parity with @sylphx/sdk. Call access_whoami first to learn your org, \
project, and env — or call project_bootstrap_unclaimed to start a temporary unclaimed project \
with zero prior credentials. Use sylphx_pillars_overview and sylphx_diagnose_protocols (or read \
sylphx://pillars and sylphx://protocols/drop-in resources) to explore all 8 pillars and drop-in \
protocols. High-level agent tools include compute_deploy_zero_config, compute_sandbox_fork, \
data_database_branch, data_database_branches_list, and flow_workflow_inspect. Resource names are \
full paths such as orgs/{org}/projects/{project}/envs/{env}/databases/{id}. Use \
sylphx_search_methods to find any method, sylphx_describe_method for its input schema, and \
sylphx_call to call it; destructive methods need confirm: true.";

/// How many search hits `sylphx_search_methods` returns.
const SEARCH_LIMIT: usize = 20;

/// Who the server answers: a local stdio session (the user's own key, every
/// served method) or the remote door (a connected app: read-only methods
/// only until write step-up ships).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Local,
    RemoteReadOnly,
}

/// The parsed manifest, shared by every server of the process. The remote
/// door builds a [`Server`] per request, so the manifest is parsed once.
#[derive(Debug)]
pub struct Catalog {
    /// Core and meta tools of served methods, as `tools/list` returns them
    /// locally.
    local_tools: Vec<Value>,
    /// The same, minus every method that is not read-only, with the meta
    /// tools described as read-only.
    remote_tools: Vec<Value>,
    catalog: Vec<Value>,
}

/// An entry with no `served` field is served; only `served: false` is not.
fn is_served(entry: &Value) -> bool {
    entry["served"] != false
}

/// Read permissions the remote door never serves, whatever the bearer holds:
/// a prompt-injected connector must not read a secret (remote-mcp design D8).
const REMOTE_EXCLUDED_PERMISSIONS: &[&str] = &["secrets:read"];

/// Whether the remote door may show and call `entry`: a read-only method
/// whose permission is a read scope (or whoami), less the D8 exclusions. An
/// `effect: read` method guarded by a write or exec permission (a database's
/// `:connect`, which returns its credentials; a sandbox file read) is not, so
/// a plain Access key on the door reaches no more than an OAuth grant would.
fn remote_callable(entry: &Value) -> bool {
    let permission = entry["permission"].as_str().unwrap_or_default();
    entry["effect"] == "read"
        && (permission == "access:whoami" || permission.ends_with(":read"))
        && !REMOTE_EXCLUDED_PERMISSIONS.contains(&permission)
}

impl Catalog {
    fn parse() -> Self {
        let manifest: Value = serde_json::from_str(MANIFEST).expect("generated/tools.json is JSON");
        Self::from_manifest(manifest)
    }

    /// Parses a tool manifest JSON value into a [`Catalog`].
    pub fn from_manifest(manifest: Value) -> Self {
        let catalog: Vec<Value> = manifest["catalog"].as_array().cloned().unwrap_or_default();
        let entry_of = |tool: &str| catalog.iter().find(|e| e["tool"] == tool);
        let local_tools: Vec<Value> = manifest["tools"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|mut t| {
                // The method id is ours; MCP clients see the standard fields only.
                if let Some(o) = t.as_object_mut() {
                    o.remove("x-sylphx-method");
                    if let Some(title) = o.get("annotations").and_then(|a| a.get("title")).cloned()
                    {
                        o.insert("title".into(), title);
                    }
                    if o.get("name").and_then(Value::as_str) == Some("sylphx_search_methods") {
                        if let Some(props) = o
                            .get_mut("inputSchema")
                            .and_then(|s| s.get_mut("properties"))
                            .and_then(Value::as_object_mut)
                        {
                            props.insert(
                                "pillar".into(),
                                json!({
                                    "type": "string",
                                    "enum": ["compute", "data", "security", "flow", "comms", "observe", "ai", "money"],
                                    "description": "Optional pillar filter (compute, data, security, flow, comms, observe, ai, money)."
                                }),
                            );
                        }
                    }
                }
                t
            })
            .filter(|t| entry_of(t["name"].as_str().unwrap_or_default()).is_none_or(is_served))
            .collect();
        let remote_tools = local_tools
            .iter()
            .filter_map(|t| {
                let name = t["name"].as_str().unwrap_or_default();
                if name == "sylphx_call" {
                    let mut t = t.clone();
                    t["description"] = json!(
                        "Call any served, read-only Sylphx method by id with arguments matching its input schema. Methods that change anything are not available to connected apps yet; use an API key."
                    );
                    t["annotations"] = json!({
                        "title": "Call a read-only Sylphx method",
                        "readOnlyHint": true, "destructiveHint": false,
                        "idempotentHint": true, "openWorldHint": false
                    });
                    t["title"] = t["annotations"]["title"].clone();
                    return Some(t);
                }
                match entry_of(name) {
                    Some(e) if !remote_callable(e) => None,
                    _ => Some(t.clone()),
                }
            })
            .collect();
        Self {
            local_tools,
            remote_tools,
            catalog,
        }
    }

    /// The process-wide catalog, parsed on first use.
    pub fn shared() -> Arc<Catalog> {
        static SHARED: OnceLock<Arc<Catalog>> = OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Arc::new(Catalog::parse())))
    }
}

/// One MCP server over a Sylphx client. Without a client (no credentials),
/// search, describe, and unclaimed-project bootstrap still work, and
/// authenticated calls explain how to sign in.
pub struct Server<T> {
    client: Option<Client<T>>,
    anonymous: Option<Client<T>>,
    shared: Arc<Catalog>,
    mode: Mode,
    docs: Option<docs::DocsIndex>,
}

/// Checks the headers Streamable HTTP mirrors from the message (revision
/// 2026-07-28): `MCP-Protocol-Version` must be a revision this server speaks
/// and `Mcp-Method` must name the body's method. The error is a JSON-RPC
/// error body for an HTTP 400 (`-32020 HeaderMismatch`).
pub fn validate_headers(
    protocol_version: Option<&str>,
    mcp_method: Option<&str>,
    body: &Value,
) -> Result<(), Value> {
    let mismatch = |message: String| {
        Err(json!({
            "jsonrpc": "2.0", "id": body.get("id").cloned().unwrap_or(Value::Null),
            "error": { "code": -32020, "message": message }
        }))
    };
    if let Some(v) = protocol_version {
        if !PROTOCOL_VERSIONS.contains(&v) {
            return mismatch(format!("unsupported MCP-Protocol-Version {v}"));
        }
    }
    if let (Some(h), Some(m)) = (mcp_method, body.get("method").and_then(Value::as_str)) {
        if h != m {
            return mismatch(format!("Mcp-Method {h} does not match the body method {m}"));
        }
    }
    Ok(())
}

impl<T: Transport> Server<T> {
    /// A local server: every served method, for the user's own key.
    pub fn new(client: Option<Client<T>>) -> Self {
        Self::with_catalog(client, Catalog::shared(), Mode::Local)
    }

    /// The remote door's server: read-only methods only.
    pub fn remote(client: Option<Client<T>>) -> Self {
        Self::with_catalog(client, Catalog::shared(), Mode::RemoteReadOnly)
    }

    pub fn with_catalog(client: Option<Client<T>>, shared: Arc<Catalog>, mode: Mode) -> Self {
        Self {
            client,
            anonymous: None,
            shared,
            mode,
            docs: None,
        }
    }

    /// Attaches an unauthenticated client for zero-credential bootstrap tools
    /// (`project_bootstrap_unclaimed`), allowing local agents to start before
    /// signing in.
    pub fn with_anonymous(mut self, client: Client<T>) -> Self {
        self.anonymous = Some(client);
        self
    }

    /// Adds the read-only docs tools (`docs_search`, `docs_read`) over a
    /// search index of Markdown chunks ([`docs`]); `None` leaves them out.
    pub fn with_docs(mut self, docs: Option<docs::DocsIndex>) -> Self {
        self.docs = docs;
        self
    }

    /// The tools `tools/list` returns.
    pub fn tools(&self) -> Vec<Value> {
        let mut tools = match self.mode {
            Mode::Local => self.shared.local_tools.clone(),
            Mode::RemoteReadOnly => self.shared.remote_tools.clone(),
        };
        if self.mode == Mode::Local {
            tools.push(unclaimed_project_bootstrap_tool());
        }
        if self.docs.is_some() {
            tools.extend(docs_tools());
        }
        tools.extend(self.agent_knowledge_tools());
        tools.extend(self.pillar_tools());
        tools
    }

    /// Catalog entries this server may show and call.
    fn visible(&self, e: &Value) -> bool {
        is_served(e) && (self.mode == Mode::Local || remote_callable(e))
    }

    /// Handles one JSON-RPC message (or a batch). Returns the response, or
    /// `None` for a notification.
    pub async fn handle(&self, message: Value) -> Option<Value> {
        if let Value::Array(batch) = message {
            let mut out = Vec::new();
            for m in batch {
                if let Some(r) = Box::pin(self.handle(m)).await {
                    out.push(r);
                }
            }
            return (!out.is_empty()).then_some(Value::Array(out));
        }
        let id = message.get("id").cloned();
        let method = message
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = id else {
            // Notifications (`notifications/initialized`, `notifications/cancelled`) need no answer.
            return None;
        };
        let result = match method {
            "initialize" => Ok(self.initialize(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": self.tools() })),
            "tools/call" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.call_tool(name, args).await
            }
            "resources/list" => Ok(json!({ "resources": self.resources() })),
            "resources/templates/list" => {
                Ok(json!({ "resourceTemplates": self.resource_templates() }))
            }
            "resources/read" => {
                let uri = params
                    .get("uri")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.read_resource(uri)
            }
            "prompts/list" => Ok(json!({ "prompts": self.prompts() })),
            "prompts/get" => {
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let args = params
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                self.get_prompt(name, &args)
            }
            other => Err((-32601, format!("method not found: {other}"))),
        };
        Some(match result {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        })
    }

    fn initialize(&self, params: &Value) -> Value {
        let asked = params
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let version = PROTOCOL_VERSIONS
            .iter()
            .find(|v| **v == asked)
            .unwrap_or(&PROTOCOL_VERSIONS[0]);
        json!({
            "protocolVersion": version,
            "capabilities": {
                "tools": { "listChanged": false },
                "resources": { "subscribe": false, "listChanged": false },
                "prompts": { "listChanged": false }
            },
            "serverInfo": { "name": "sylphx", "title": "Sylphx", "version": env!("CARGO_PKG_VERSION") },
            "instructions": INSTRUCTIONS,
        })
    }

    /// `tools/call`: a tool-level failure is a result with `isError`, never a
    /// JSON-RPC error, so the model can read and correct it.
    async fn call_tool(&self, name: &str, args: Value) -> Result<Value, (i64, String)> {
        let Value::Object(mut args) = args else {
            return Ok(tool_error("arguments must be a JSON object"));
        };
        match name {
            "docs_search" | "docs_read" => Ok(self.call_docs(name, &args).await),
            "knowledge_search" | "skill_load" => Ok(self.call_agent_knowledge(name, args).await),
            "project_bootstrap_unclaimed" => Ok(self.call_project_bootstrap_unclaimed(&args).await),
            "sylphx_pillars_overview"
            | "sylphx_diagnose_protocols"
            | "data_database_branches_list"
            | "flow_workflow_inspect"
            | "compute_deploy_zero_config"
            | "compute_sandbox_fork"
            | "data_database_branch" => Ok(self.call_pillar_tool(name, &args).await),
            "sylphx_search_methods" => {
                let query = args
                    .get("query")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let pillar = match args.get("pillar").and_then(Value::as_str) {
                    Some(raw) if !raw.trim().is_empty() => {
                        let Some(id) = pillars::PillarId::parse(raw) else {
                            return Ok(tool_error(&format!(
                                "unknown pillar `{raw}`; expected one of: compute, data, security, flow, comms, observe, ai, money"
                            )));
                        };
                        Some(id)
                    }
                    _ => None,
                };
                Ok(tool_ok(
                    json!({ "methods": self.search_in_pillar(query, pillar) }),
                ))
            }
            "sylphx_describe_method" => {
                let id = args
                    .get("method_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                Ok(match self.entry(id) {
                    Some(e) => tool_ok(e.clone()),
                    None => tool_error(&format!(
                        "unknown method_id `{id}`; find one with sylphx_search_methods"
                    )),
                })
            }
            "sylphx_call" => {
                let id = args
                    .get("method_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let confirm = args
                    .get("confirm")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let call_args = args.remove("args").unwrap_or_else(|| json!({}));
                Ok(self.call_method(&id, call_args, confirm).await)
            }
            tool => {
                let Some(entry) = self.shared.catalog.iter().find(|e| e["tool"] == tool) else {
                    return Err((-32602, format!("unknown tool: {tool}")));
                };
                if !self.tools().iter().any(|t| t["name"] == tool) {
                    return Err((-32602, format!("unknown tool: {tool}; use sylphx_call")));
                }
                let id = entry["method_id"].as_str().unwrap_or_default().to_string();
                let confirm = args
                    .remove("confirm")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                Ok(self.call_method(&id, Value::Object(args), confirm).await)
            }
        }
    }

    /// `project_bootstrap_unclaimed`: zero-credential bootstrap of an unclaimed
    /// project (`POST /v1/unclaimed-projects`), local stdio mode only.
    async fn call_project_bootstrap_unclaimed(&self, args: &Map<String, Value>) -> Value {
        if self.mode != Mode::Local {
            return tool_error(
                "project_bootstrap_unclaimed is only available in local MCP sessions",
            );
        }
        if args.keys().any(|k| k != "name" && k != "services") {
            return tool_error(
                "project_bootstrap_unclaimed only accepts optional `name` and `services`",
            );
        }
        let mut body = Map::new();
        if let Some(name) = args.get("name") {
            let Some(s) = name.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return tool_error("`name` must be a non-empty string");
            };
            body.insert("name".into(), json!(s));
        }
        if let Some(services) = args.get("services") {
            let Some(arr) = services.as_array() else {
                return tool_error("`services` must be an array of service names");
            };
            let mut list = Vec::with_capacity(arr.len());
            for item in arr {
                let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                    return tool_error("every entry in `services` must be a non-empty string");
                };
                list.push(s.to_string());
            }
            if !list.is_empty() {
                body.insert("services".into(), json!(list));
            }
        }
        let Some(client) = self.anonymous.as_ref().or(self.client.as_ref()) else {
            return tool_error(
                "no HTTP transport configured for unclaimed project bootstrap; run `sylphx init --unclaimed` or restart `sylphx mcp`",
            );
        };
        match client
            .call::<Value>(HttpRequest {
                method: "POST",
                path: "/v1/unclaimed-projects".into(),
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

    /// `docs_search` and `docs_read`, when the server has a docs index.
    async fn call_docs(&self, name: &str, args: &Map<String, Value>) -> Value {
        let Some(index) = &self.docs else {
            return tool_error(&format!(
                "{name} needs a docs index: set {} (and {} when the index holds several sources), then restart the server",
                docs::INDEX_ENV,
                docs::SOURCE_ENV
            ));
        };
        let Some(client) = &self.client else {
            return tool_error(
                "no Sylphx credentials: set SYLPHX_API_KEY (an Access key) or run `sylphx login`, then restart the server",
            );
        };
        let text = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or_default();
        let number = |k: &str| args.get(k).and_then(Value::as_u64);
        let result = if name == "docs_search" {
            docs::search(
                client,
                index,
                text("query"),
                number("limit").map(|n| n.min(u64::from(u32::MAX)) as u32),
            )
            .await
        } else {
            docs::read(
                client,
                index,
                text("path"),
                number("start_line").map(|n| n as usize),
                number("end_line").map(|n| n as usize),
            )
            .await
        };
        match result {
            Ok(v) => tool_ok(v),
            Err(e) => error_result(e),
        }
    }

    fn entry(&self, method_id: &str) -> Option<&Value> {
        self.shared
            .catalog
            .iter()
            .find(|e| e["method_id"] == method_id && self.visible(e))
    }

    /// Every catalog entry scored by how many query words its id, tool name,
    /// or description contains; best first.
    pub fn search(&self, query: &str) -> Vec<Value> {
        self.search_in_pillar(query, None)
    }

    /// Searches visible catalog entries, optionally restricted to one of the 8 pillars.
    pub fn search_in_pillar(&self, query: &str, pillar: Option<pillars::PillarId>) -> Vec<Value> {
        let words: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .map(str::to_lowercase)
            .collect();
        let mut hits: Vec<(usize, &Value)> = self
            .shared
            .catalog
            .iter()
            .filter(|e| self.visible(e))
            .filter(|e| {
                pillar.is_none_or(|p| {
                    pillars::pillar_for_method(e["method_id"].as_str().unwrap_or_default())
                        == Some(p)
                })
            })
            .filter_map(|e| {
                let hay = format!(
                    "{} {} {}",
                    e["method_id"].as_str().unwrap_or_default(),
                    e["tool"].as_str().unwrap_or_default(),
                    e["description"].as_str().unwrap_or_default()
                )
                .to_lowercase();
                let score = words.iter().filter(|w| hay.contains(w.as_str())).count();
                (words.is_empty() || score > 0).then_some((score, e))
            })
            .collect();
        hits.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1["method_id"].as_str().cmp(&b.1["method_id"].as_str()))
        });
        hits.into_iter()
            .take(SEARCH_LIMIT)
            .map(|(_, e)| {
                let method_id = e["method_id"].as_str().unwrap_or_default();
                json!({
                    "method_id": e["method_id"],
                    "tool": e["tool"],
                    "pillar": pillars::pillar_for_method(method_id).map(pillars::PillarId::as_str),
                    "effect": e["effect"],
                    "long_running": e["long_running"],
                    "summary": e["description"].as_str().unwrap_or_default().split("\n\n").next().unwrap_or_default().replace('\n', " "),
                })
            })
            .collect()
    }

    async fn call_method(&self, method_id: &str, args: Value, confirm: bool) -> Value {
        let Some(entry) = self.entry(method_id) else {
            // Say why when the method exists but this server may not call it.
            if let Some(e) = self
                .shared
                .catalog
                .iter()
                .find(|e| e["method_id"] == method_id)
            {
                return tool_error(&if !is_served(e) {
                    format!("{method_id} is not available yet (its service is not served)")
                } else if e["effect"] != "read" {
                    format!(
                        "{method_id} changes data: not available to connected apps yet; use an API key"
                    )
                } else {
                    format!(
                        "{method_id} returns credentials or secrets: not available to connected apps; use an API key"
                    )
                });
            }
            return tool_error(&format!(
                "unknown method_id `{method_id}`; find one with sylphx_search_methods"
            ));
        };
        if entry["effect"] == "destructive" && !confirm {
            return tool_error(&format!(
                "{method_id} is destructive: repeat the call with confirm: true once the user has agreed"
            ));
        }
        let Some(client) = &self.client else {
            return tool_error(
                "no Sylphx credentials: set SYLPHX_API_KEY (an Access key) or run `sylphx login`, then restart the server",
            );
        };
        if method_id == "sandboxes.leases.exec" {
            let Some(key) = args["idempotency_key"]
                .as_str()
                .filter(|key| !key.is_empty())
            else {
                return tool_error("Exec needs an explicit stable idempotency_key. Save it with the complete request before calling, and reuse both after a disconnect.");
            };
            let pending = || {
                tool_ok(json!({
                    "status": "pending", "idempotency_key": key,
                    "request": args, "retry_after_ms": 5000,
                    "detail": "Observation is pending. Repeat this exact request and key. Disconnecting does not cancel the command; cancelExec requests cancellation."
                }))
            };
            // One tool result stays bounded even when its SDK transport keeps
            // observing. Dropping that observer never stops or rekeys the effect.
            return match tokio::time::timeout(
                std::time::Duration::from_secs(25),
                client.invoke(method_id, args.clone()),
            )
            .await
            {
                Ok(Ok(value)) => tool_ok(value),
                Ok(Err(Error::Api { code, .. })) if code.as_str() == "IDEMPOTENCY_IN_PROGRESS" => {
                    pending()
                }
                Ok(Err(error)) => error_result(error),
                Err(_) => pending(),
            };
        }
        match client.invoke(method_id, args).await {
            Ok(value) if entry["long_running"] == true => match wait_once(client, value).await {
                Ok(v) => tool_ok(v),
                Err(e) => error_result(e),
            },
            Ok(value) => tool_ok(value),
            Err(e) => error_result(e),
        }
    }
}

/// Waits up to 30 s for an Operation; returns it as it stands then (the model
/// can call again), or its settled response.
async fn wait_once<T: Transport>(client: &Client<T>, operation: Value) -> Result<Value, Error> {
    if operation["done"] == true {
        return Ok(settled(operation));
    }
    let Some(name) = operation["name"].as_str().filter(|n| !n.is_empty()) else {
        return Ok(operation);
    };
    let op: Value = client
        .call(HttpRequest {
            method: "POST",
            path: format!("/v1/{name}:wait"),
            query: vec![("timeout".into(), "30s".into())],
            body: Some(json!({})),
            mutation: false,
            origin: None,
            effect_ids: false,
        })
        .await?;
    Ok(if op["done"] == true { settled(op) } else { op })
}

/// A done Operation's response (without `@type`), or the Operation itself
/// when it carries an error.
fn settled(op: Value) -> Value {
    match op.get("response") {
        Some(Value::Object(r)) => {
            let mut r = r.clone();
            r.remove("@type");
            Value::Object(r)
        }
        _ => op,
    }
}

/// The zero-credential unclaimed project bootstrap tool (`POST /v1/unclaimed-projects`).
fn unclaimed_project_bootstrap_tool() -> Value {
    json!({
        "name": "project_bootstrap_unclaimed",
        "title": "Bootstrap an unclaimed project",
        "description": "Create a temporary unclaimed Sylphx project with zero prior credentials (POST /v1/unclaimed-projects). Returns the project, environment, temporary secret/publishable keys, expiry, and a claim_url to hand to a human to claim ownership.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "name": {
                    "type": "string",
                    "description": "Optional project name or slug."
                },
                "services": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional list of services to enable (defaults to hosting, build, data, auth)."
                }
            },
            "additionalProperties": false
        },
        "annotations": {
            "title": "Bootstrap an unclaimed project",
            "readOnlyHint": false,
            "destructiveHint": false,
            "idempotentHint": false,
            "openWorldHint": false
        }
    })
}

/// The docs tools' definitions (read-only, closed-world).
fn docs_tools() -> Vec<Value> {
    let annotations = |title: &str| {
        json!({
            "title": title, "readOnlyHint": true, "destructiveHint": false,
            "idempotentHint": true, "openWorldHint": false
        })
    };
    vec![
        json!({
            "name": "docs_search",
            "title": "Search the docs",
            "description": "Search the configured documentation (Markdown indexed by heading) and get the best sections, each as path:line with the matching line. Words must all match; \"quoted phrases\", `or` and `-word` work. Read a hit with docs_read.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "What to look for, e.g. rate limits"},
                    "limit": {"type": "integer", "minimum": 1, "maximum": docs::MAX_SEARCH_LIMIT, "description": "Hits to return; default 8"}
                },
                "required": ["query"],
                "additionalProperties": false
            },
            "annotations": annotations("Search the docs"),
        }),
        json!({
            "name": "docs_read",
            "title": "Read a doc",
            "description": "Read a documentation file by path, whole or a line range, as indexed. Without end_line at most 600 lines come back; `truncated` says whether more follow.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "The file's path, e.g. docs/api/limits.md"},
                    "start_line": {"type": "integer", "minimum": 1, "description": "First line, 1-based; default 1"},
                    "end_line": {"type": "integer", "minimum": 1, "description": "Last line, inclusive"}
                },
                "required": ["path"],
                "additionalProperties": false
            },
            "annotations": annotations("Read a doc"),
        }),
    ]
}

fn tool_ok(value: Value) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_default();
    let mut out = Map::new();
    out.insert("content".into(), json!([{ "type": "text", "text": text }]));
    if value.is_object() {
        out.insert("structuredContent".into(), value);
    }
    out.insert("isError".into(), json!(false));
    Value::Object(out)
}

fn tool_error(message: &str) -> Value {
    json!({ "content": [{ "type": "text", "text": message }], "isError": true })
}

fn error_result(e: Error) -> Value {
    match e {
        Error::Api { problem, .. } => {
            let p = serde_json::to_value(&*problem).unwrap_or_default();
            json!({ "content": [{ "type": "text", "text": serde_json::to_string_pretty(&p).unwrap_or_default() }], "isError": true })
        }
        other => tool_error(&other.to_string()),
    }
}
