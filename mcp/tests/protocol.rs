//! The MCP server over a recording transport: the handshake, the tool list,
//! core and meta tools, confirmation of destructive calls, and errors.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};
use sylphx::{Client, Error, HttpRequest, HttpResponse, Transport};
use sylphx_mcp::Server;

#[derive(Clone, Default)]
struct Recorder {
    sent: Arc<Mutex<Vec<HttpRequest>>>,
    replies: Arc<Mutex<VecDeque<(u16, Value)>>>,
}

impl Transport for Recorder {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, Error> {
        self.sent.lock().unwrap().push(request);
        let (status, body) = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| Error::Transport("no reply queued".into()))?;
        Ok(HttpResponse {
            status,
            request_id: Some("req_t".into()),
            body: serde_json::to_vec(&body).unwrap(),
        })
    }
}

fn server(replies: Vec<(u16, Value)>) -> Server<Recorder> {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend(replies);
    Server::new(Some(Client::new(rec)))
}

#[tokio::test]
async fn exec_requires_a_saved_key_and_returns_recoverable_pending_or_terminal_unknown() {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend([
        (
            409,
            json!({"code":"IDEMPOTENCY_IN_PROGRESS","retryable":true,"effect":"applied"}),
        ),
        (
            200,
            json!({"exit_code":7,"execution_id":"one-dispatch","idempotency_key":"saved-key"}),
        ),
        (
            409,
            json!({"code":"EXEC_OUTCOME_UNKNOWN","retryable":false,"effect":"unknown"}),
        ),
    ]);
    let s = Server::new(Some(Client::new(rec.clone())));
    let mut args =
        json!({"name":"orgs/o/projects/p/envs/e/leases/l","command":["true"],"timeout":"180s"});
    let invoke = |args| json!({"name":"sylphx_call","arguments":{"method_id":"sandboxes.leases.exec","args":args}});
    let missing = call(&s, "tools/call", invoke(args.clone())).await;
    assert_eq!(missing["result"]["isError"], true);
    assert!(rec.sent.lock().unwrap().is_empty());
    args["idempotency_key"] = json!("saved-key");
    let pending = call(&s, "tools/call", invoke(args.clone())).await;
    assert_eq!(pending["result"]["isError"], false);
    assert_eq!(pending["result"]["structuredContent"]["status"], "pending");
    assert_eq!(pending["result"]["structuredContent"]["request"], args);
    let terminal = call(&s, "tools/call", invoke(args.clone())).await;
    assert_eq!(
        terminal["result"]["structuredContent"]["execution_id"],
        "one-dispatch"
    );
    let unknown = call(&s, "tools/call", invoke(args)).await;
    assert_eq!(unknown["result"]["isError"], true);
    let sent = rec.sent.lock().unwrap();
    assert_eq!(sent.len(), 3);
    assert!(sent.iter().all(|request| request == &sent[0]));
}

#[tokio::test(start_paused = true)]
async fn exec_observation_deadline_returns_the_original_request_without_a_second_dispatch() {
    struct Silent;
    impl Transport for Silent {
        async fn send(&self, _: HttpRequest) -> Result<HttpResponse, Error> {
            std::future::pending().await
        }
    }
    let s = Server::new(Some(Client::new(Silent)));
    let args = json!({"name":"orgs/o/projects/p/envs/e/leases/l","command":["sleep","130"],"timeout":"180s","idempotency_key":"saved-key"});
    let start = tokio::time::Instant::now();
    let result = call(
        &s,
        "tools/call",
        json!({"name":"sylphx_call","arguments":{"method_id":"sandboxes.leases.exec","args":args}}),
    )
    .await;
    assert_eq!(start.elapsed(), std::time::Duration::from_secs(25));
    assert_eq!(result["result"]["isError"], false);
    assert_eq!(result["result"]["structuredContent"]["status"], "pending");
    assert_eq!(result["result"]["structuredContent"]["request"], args);
}

async fn call<T: Transport>(s: &Server<T>, method: &str, params: Value) -> Value {
    s.handle(json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
        .await
        .expect("a request gets a response")
}

#[tokio::test]
async fn initialize_negotiates_the_protocol_version() {
    let s = server(vec![]);
    let r = call(&s, "initialize", json!({"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}})).await;
    assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(r["result"]["serverInfo"]["name"], "sylphx");
    assert!(r["result"]["capabilities"]["tools"].is_object());
    let r = call(&s, "initialize", json!({"protocolVersion": "1999-01-01"})).await;
    assert_eq!(
        r["result"]["protocolVersion"],
        sylphx_mcp::PROTOCOL_VERSIONS[0]
    );
    assert!(s
        .handle(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .await
        .is_none());
}

#[tokio::test]
async fn tools_list_has_core_and_meta_tools() {
    let s = server(vec![]);
    let r = call(&s, "tools/list", json!({})).await;
    let names: Vec<&str> = r["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    for want in [
        "access_whoami",
        "data_databases_create",
        "sylphx_search_methods",
        "sylphx_describe_method",
        "sylphx_call",
    ] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    for t in r["result"]["tools"].as_array().unwrap() {
        assert!(t.get("x-sylphx-method").is_none());
        assert_eq!(t["inputSchema"]["type"], "object");
        assert!(t["name"].as_str().unwrap().len() <= 60);
    }
}

#[tokio::test]
async fn a_core_tool_calls_its_method() {
    let s = server(vec![(
        200,
        json!({"principal": "principal_a", "org": "orgs/org_a"}),
    )]);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "access_whoami", "arguments": {}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(r["result"]["structuredContent"]["org"], "orgs/org_a");
}

#[tokio::test]
async fn search_describe_and_call_reach_every_method() {
    let s = server(vec![(
        200,
        json!({"name": "orgs/org_a/projects/p/envs/e/api_keys/k"}),
    )]);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_search_methods", "arguments": {"query": "revoke api key"}}),
    )
    .await;
    let hits = r["result"]["structuredContent"]["methods"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(hits[0]["method_id"], "access.api_keys.revoke");

    let r = call(&s, "tools/call", json!({"name": "sylphx_describe_method", "arguments": {"method_id": "access.api_keys.revoke"}})).await;
    assert_eq!(r["result"]["structuredContent"]["effect"], "destructive");
    assert_eq!(
        r["result"]["structuredContent"]["input_schema"]["required"],
        json!(["name", "confirm"])
    );

    let args = json!({"method_id": "access.api_keys.revoke", "args": {"name": "orgs/org_a/projects/p/envs/e/api_keys/k"}});
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_call", "arguments": args}),
    )
    .await;
    assert_eq!(
        r["result"]["isError"], true,
        "destructive without confirm is refused"
    );

    let mut args = args;
    args["confirm"] = json!(true);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_call", "arguments": args}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
}

#[tokio::test]
async fn a_problem_body_is_a_tool_error() {
    let s = server(vec![(
        403,
        json!({"code": "PERMISSION_DENIED", "status": 403, "detail": "missing scope data:write", "retryable": false}),
    )]);
    let r = call(&s, "tools/call", json!({"name": "sylphx_call", "arguments": {"method_id": "data.databases.get", "args": {"name": "orgs/o/projects/p/envs/e/databases/main"}}})).await;
    assert_eq!(r["result"]["isError"], true);
    assert!(r["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("PERMISSION_DENIED"));
}

#[tokio::test]
async fn without_credentials_calls_explain_how_to_sign_in() {
    let s: Server<Recorder> = Server::new(None);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "access_whoami", "arguments": {}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
    assert!(r["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("SYLPHX_API_KEY"));
    let r = call(&s, "nope/nope", json!({})).await;
    assert_eq!(r["error"]["code"], -32601);
}

fn remote(replies: Vec<(u16, Value)>) -> Server<Recorder> {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend(replies);
    Server::remote(Some(Client::new(rec)))
}

#[tokio::test]
async fn both_protocol_eras_negotiate_and_mint_no_session() {
    let s = remote(vec![]);
    for v in ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"] {
        let r = call(&s, "initialize", json!({"protocolVersion": v})).await;
        assert_eq!(r["result"]["protocolVersion"], v);
        assert!(r["result"].get("sessionId").is_none());
    }
    assert_eq!(sylphx_mcp::PROTOCOL_VERSIONS[0], "2026-07-28");
    // `_meta` on a stateless request is accepted and ignored.
    let r = call(
        &s,
        "tools/list",
        json!({"_meta": {"io.modelcontextprotocol/protocolVersion": "2026-07-28"}}),
    )
    .await;
    assert!(r["result"]["tools"].is_array());
}

#[test]
fn header_validation_follows_the_body() {
    use sylphx_mcp::validate_headers;
    let body = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/list"});
    assert!(validate_headers(Some("2026-07-28"), Some("tools/list"), &body).is_ok());
    assert!(validate_headers(None, None, &body).is_ok());
    let e = validate_headers(None, Some("tools/call"), &body).unwrap_err();
    assert_eq!(e["error"]["code"], -32020);
    assert_eq!(e["id"], 7);
    let e = validate_headers(Some("1999-01-01"), None, &body).unwrap_err();
    assert_eq!(e["error"]["code"], -32020);
}

fn manifest() -> Value {
    serde_json::from_str(sylphx_mcp::MANIFEST).unwrap()
}

#[tokio::test]
async fn remote_lists_only_served_read_only_tools() {
    let m = manifest();
    let cat = m["catalog"].as_array().unwrap();
    let s = remote(vec![]);
    let r = call(&s, "tools/list", json!({})).await;
    let tools = r["result"]["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    for t in tools {
        let name = t["name"].as_str().unwrap();
        if let Some(e) = cat.iter().find(|e| e["tool"] == name) {
            assert_ne!(e["served"], false, "{name} is unserved");
            assert_eq!(e["effect"], "read", "{name} is not read-only");
            let p = e["permission"].as_str().unwrap();
            assert!(
                (p.ends_with(":read") || p == "access:whoami") && p != "secrets:read",
                "{name}: {p}"
            );
        }
    }
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"access_whoami"));
    assert!(names.contains(&"sylphx_call"));
    assert!(!names.contains(&"data_databases_create"));
    assert!(!names.contains(&"access_projects_create"));
    let call_tool = tools.iter().find(|t| t["name"] == "sylphx_call").unwrap();
    assert_eq!(call_tool["annotations"]["readOnlyHint"], true);
}

#[tokio::test]
async fn local_never_lists_an_unserved_tool() {
    let m = manifest();
    let cat = m["catalog"].as_array().unwrap();
    let s = server(vec![]);
    let r = call(&s, "tools/list", json!({})).await;
    let names: Vec<&str> = r["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"data_databases_create"));
    for n in names {
        if let Some(e) = cat.iter().find(|e| e["tool"] == n) {
            assert_ne!(e["served"], false, "{n}");
        }
    }
}

#[tokio::test]
async fn remote_refuses_writes_and_unserved_methods_and_hides_them() {
    let mut m = manifest();
    let unserved = "access.projects.list";
    for entry in m["catalog"].as_array_mut().unwrap() {
        if entry["method_id"] == unserved {
            entry["served"] = json!(false);
        }
    }
    let cat = m["catalog"].as_array().unwrap();
    let s = Server::with_catalog(
        Some(Client::new(Recorder::default())),
        Arc::new(sylphx_mcp::Catalog::from_manifest(m.clone())),
        sylphx_mcp::Mode::RemoteReadOnly,
    );
    let r = call(&s, "tools/call", json!({"name": "sylphx_call", "arguments": {"method_id": "access.projects.create", "args": {}}})).await;
    assert_eq!(r["result"]["isError"], true);
    assert!(r["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("API key"));
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_call", "arguments": {"method_id": unserved, "args": {}}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
    assert!(r["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("not available yet"));
    // Hidden from describe and search.
    let r = call(&s, "tools/call", json!({"name": "sylphx_describe_method", "arguments": {"method_id": "access.projects.create"}})).await;
    assert_eq!(r["result"]["isError"], true);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_search_methods", "arguments": {"query": unserved}}),
    )
    .await;
    let hits = r["result"]["structuredContent"]["methods"]
        .as_array()
        .unwrap();
    assert!(hits.iter().all(|h| h["method_id"] != unserved));
    // Read-effect methods that return credentials or secrets are refused
    // and hidden, whatever key the bearer is: a database's connection
    // credentials (`data:write`), a secret's value, a sandbox file.
    for id in [
        "data.databases.connect",
        "secrets.secrets.get",
        "secrets.secret_versions.get",
        "sandboxes.leases.read_file",
    ] {
        assert!(cat.iter().any(|e| e["method_id"] == id), "{id}");
        let r = call(
            &s,
            "tools/call",
            json!({"name": "sylphx_call", "arguments": {"method_id": id, "args": {}}}),
        )
        .await;
        assert_eq!(r["result"]["isError"], true, "{id}");
        assert!(
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("credentials or secrets"),
            "{id}"
        );
        let r = call(
            &s,
            "tools/call",
            json!({"name": "sylphx_search_methods", "arguments": {"query": id}}),
        )
        .await;
        let hits = r["result"]["structuredContent"]["methods"]
            .as_array()
            .unwrap();
        assert!(hits.iter().all(|h| h["method_id"] != id), "{id}");
    }
    // A write core tool is unknown remotely.
    let r = call(
        &s,
        "tools/call",
        json!({"name": "data_databases_create", "arguments": {}}),
    )
    .await;
    assert!(r["error"].is_object());
    // No request ever left.
    assert!(s
        .tools()
        .iter()
        .all(|t| t["name"] != "data_databases_create"));
}

#[tokio::test]
async fn skill_load_returns_one_pinned_skill_not_the_other_instructions() {
    let version = "orgs/o/projects/p/envs/e/agents/a/agent_versions/v";
    let s = server(vec![(
        200,
        json!({"name":version,"spec":{"skills":[
        {"name":"delivery","instructions":"immutable delivery instructions"},
        {"name":"other","instructions":"not requested"}]}}),
    )]);
    let r = call(
        &s,
        "tools/call",
        json!({"name":"skill_load","arguments":{
        "agent_version":version,"name":"delivery"}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false);
    assert_eq!(
        r["result"]["structuredContent"]["skill"]["instructions"],
        "immutable delivery instructions"
    );
    assert_eq!(r["result"]["structuredContent"]["agent_version"], version);
    assert!(!r["result"]["content"].to_string().contains("not requested"));
}

#[tokio::test]
async fn skill_load_rejects_mutable_agent_reference() {
    let s = server(vec![]);
    let r = call(
        &s,
        "tools/call",
        json!({"name":"skill_load","arguments":{
        "agent_version":"orgs/o/projects/p/envs/e/agents/a","name":"delivery"}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
}

#[tokio::test]
async fn retired_knowledge_search_is_refused_when_service_unserved() {
    let mut m = manifest();
    for entry in m["catalog"].as_array_mut().unwrap() {
        if entry["method_id"] == "knowledge.entities.recall" {
            entry["served"] = json!(false);
        }
    }
    let s = Server::with_catalog(
        Some(Client::new(Recorder::default())),
        Arc::new(sylphx_mcp::Catalog::from_manifest(m)),
        sylphx_mcp::Mode::Local,
    );
    let r = call(&s,"tools/call",json!({"name":"knowledge_search","arguments":{
        "parent":"orgs/o/projects/p/envs/e","query":"customer preference","max_hops":0,"max_facts":2}})).await;
    assert_eq!(r["result"]["isError"], true);
    assert!(r["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .contains("not served"));
}

#[tokio::test]
async fn remote_mode_exposes_served_read_only_knowledge_tools_and_hides_writes() {
    let s = Server::remote(None::<Client<Recorder>>);
    let names: Vec<Value> = s
        .tools()
        .into_iter()
        .map(|tool| tool["name"].clone())
        .collect();
    assert!(names.contains(&json!("knowledge_search")));
    assert!(names.contains(&json!("knowledge_recall")));
    assert!(!names.contains(&json!("knowledge_remember")));
    assert!(names.contains(&json!("skill_load")));
    assert!(!names.contains(&json!("project_bootstrap_unclaimed")));
}

#[tokio::test]
async fn project_bootstrap_unclaimed_works_anonymously_in_local_mode() {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().push_back((
        201,
        json!({
            "id": "prj_u1",
            "org": "orgs/org_u1",
            "project": "orgs/org_u1/projects/prj_u1",
            "project_slug": "demo",
            "environment": "orgs/org_u1/projects/prj_u1/envs/env_u1",
            "key": "sylphx_sk_u1",
            "publishable_key": "sylphx_pk_u1",
            "claim_url": "https://sylphx.com/claim/tok_u1",
            "claim_expires_at": "2026-11-20T00:00:00Z",
            "expires_at": "2026-11-26T00:00:00Z",
            "services": ["hosting", "data"],
        }),
    ));
    // No authenticated client at all — only the anonymous bootstrap transport.
    let s = Server::new(None).with_anonymous(Client::new(rec.clone()));
    let list = call(&s, "tools/list", json!({})).await;
    assert!(list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["name"] == "project_bootstrap_unclaimed"));
    let r = call(
        &s,
        "tools/call",
        json!({
            "name": "project_bootstrap_unclaimed",
            "arguments": {"name": "demo", "services": ["hosting", "data"]}
        }),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["structuredContent"]["claim_url"],
        "https://sylphx.com/claim/tok_u1"
    );
    let sent = rec.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].method, "POST");
    assert_eq!(sent[0].path, "/v1/unclaimed-projects");
    assert_eq!(
        sent[0].body,
        Some(json!({"name": "demo", "services": ["hosting", "data"]}))
    );
}

#[tokio::test]
async fn project_bootstrap_unclaimed_is_refused_in_remote_read_only_mode() {
    let s = Server::remote(None::<Client<Recorder>>);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "project_bootstrap_unclaimed", "arguments": {}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], true);
}

#[tokio::test]
async fn initialize_advertises_tools_resources_and_prompts() {
    let s = server(vec![]);
    let r = call(&s, "initialize", json!({"protocolVersion": "2026-07-28"})).await;
    assert!(r["result"]["capabilities"]["tools"].is_object());
    assert!(r["result"]["capabilities"]["resources"].is_object());
    assert!(r["result"]["capabilities"]["prompts"].is_object());
}

#[tokio::test]
async fn pillars_overview_covers_all_eight_pillars_offline_and_by_filter() {
    let s: Server<Recorder> = Server::new(None);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_pillars_overview", "arguments": {}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["structuredContent"]["pillar_count"], 8);
    let ids: Vec<&str> = r["result"]["structuredContent"]["pillars"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["compute", "data", "security", "flow", "comms", "observe", "ai", "money"]
    );

    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_pillars_overview", "arguments": {"pillar": "flow"}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["structuredContent"]["sdk_entrypoint"],
        "sylphx.flow"
    );
    assert!(r["result"]["structuredContent"]["visible_methods"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["method_id"] == "workflows.runs.read_history"));
}

#[tokio::test]
async fn search_methods_supports_pillar_filter() {
    let s: Server<Recorder> = Server::new(None);
    let r = call(
        &s,
        "tools/call",
        json!({"name": "sylphx_search_methods", "arguments": {"query": "list", "pillar": "data"}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    let hits = r["result"]["structuredContent"]["methods"]
        .as_array()
        .unwrap();
    assert!(!hits.is_empty());
    assert!(hits.iter().all(|h| h["pillar"] == "data"));
}

#[tokio::test]
async fn diagnose_protocols_runs_offline_and_live_probes() {
    let offline: Server<Recorder> = Server::new(None);
    let r = call(
        &offline,
        "tools/call",
        json!({"name": "sylphx_diagnose_protocols", "arguments": {}}),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["structuredContent"]["live_probes_executed"], 0);
    assert!(
        r["result"]["structuredContent"]["summary"]["total_protocols"]
            .as_u64()
            .unwrap()
            >= 8
    );

    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend([
        (
            200,
            json!({"workflows": [{"name": "orgs/o/projects/p/envs/e/workflows/w1"}]}),
        ),
        (200, json!({"ai_models": [{"name": "aiModels/gpt-4o"}]})),
    ]);
    let live = Server::new(Some(Client::new(rec.clone())));
    let r = call(
        &live,
        "tools/call",
        json!({
            "name": "sylphx_diagnose_protocols",
            "arguments": {
                "parent": "orgs/o/projects/p/envs/e",
                "pillars": ["flow", "ai"]
            }
        }),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["structuredContent"]["live_probes_executed"], 2);
    let protos = r["result"]["structuredContent"]["protocols"]
        .as_array()
        .unwrap();
    assert_eq!(protos.len(), 2);
    assert!(protos.iter().all(|p| p["status"] == "live_ok"));
}

#[tokio::test]
async fn compute_deploy_zero_config_deploys_and_is_local_only() {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().push_back((
        200,
        json!({
            "name": "orgs/o/projects/p/envs/e/operations/op_1",
            "done": true,
            "response": {
                "@type": "type.sylphx.com/release.Release",
                "name": "orgs/o/projects/p/envs/e/releases/rel_1",
                "state": "SERVING"
            }
        }),
    ));
    let s = Server::new(Some(Client::new(rec.clone())));
    let r = call(
        &s,
        "tools/call",
        json!({
            "name": "compute_deploy_zero_config",
            "arguments": {"parent": "orgs/o/projects/p/envs/e"}
        }),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["structuredContent"]["name"],
        "orgs/o/projects/p/envs/e/releases/rel_1"
    );

    let r_remote = call(
        &Server::remote(None::<Client<Recorder>>),
        "tools/call",
        json!({
            "name": "compute_deploy_zero_config",
            "arguments": {"parent": "orgs/o/projects/p/envs/e"}
        }),
    )
    .await;
    assert_eq!(r_remote["result"]["isError"], true);
}

#[tokio::test]
async fn compute_sandbox_fork_snapshots_and_boots_forked_lease() {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend([
        (
            200,
            json!({
                "name": "orgs/o/projects/p/envs/e/snapshots/snap_1",
                "spec": {"source_lease": "orgs/o/projects/p/envs/e/leases/l_src"}
            }),
        ),
        (
            200,
            json!({
                "name": "orgs/o/projects/p/envs/e/leases/l_fork",
                "spec": {"source_snapshot": "orgs/o/projects/p/envs/e/snapshots/snap_1"}
            }),
        ),
    ]);
    let s = Server::new(Some(Client::new(rec.clone())));
    let r = call(
        &s,
        "tools/call",
        json!({
            "name": "compute_sandbox_fork",
            "arguments": {
                "parent": "orgs/o/projects/p/envs/e",
                "source_lease": "orgs/o/projects/p/envs/e/leases/l_src",
                "ttl": "600s"
            }
        }),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(
        r["result"]["structuredContent"]["snapshot"]["name"],
        "orgs/o/projects/p/envs/e/snapshots/snap_1"
    );
    assert_eq!(
        r["result"]["structuredContent"]["lease"]["name"],
        "orgs/o/projects/p/envs/e/leases/l_fork"
    );
    assert_eq!(rec.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn data_database_branch_and_branches_list_call_branch_endpoints() {
    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend([
        (200, json!({"id": "db_branch_1", "status": "creating"})),
        (
            200,
            json!({"branches": [{"id": "db_branch_1", "status": "ready"}]}),
        ),
    ]);
    let s = Server::new(Some(Client::new(rec.clone())));
    let created = call(
        &s,
        "tools/call",
        json!({
            "name": "data_database_branch",
            "arguments": {"database_id": "db_main", "name": "pr-42", "fast": true}
        }),
    )
    .await;
    assert_eq!(created["result"]["isError"], false, "{created}");
    assert_eq!(created["result"]["structuredContent"]["id"], "db_branch_1");

    let listed = call(
        &s,
        "tools/call",
        json!({
            "name": "data_database_branches_list",
            "arguments": {"project_id": "prj_1"}
        }),
    )
    .await;
    assert_eq!(listed["result"]["isError"], false, "{listed}");
    assert_eq!(
        listed["result"]["structuredContent"]["branches"][0]["id"],
        "db_branch_1"
    );

    {
        let sent = rec.sent.lock().unwrap();
        assert_eq!(sent[0].method, "POST");
        assert_eq!(sent[0].path, "/resources/db_main/branch");
        assert_eq!(sent[1].method, "GET");
        assert_eq!(sent[1].path, "/projects/prj_1/preview-envs/branch-dbs");
    }

    // Branch creation is refused remotely; listing remains read-only.
    let remote_s = Server::remote(None::<Client<Recorder>>);
    let refused = call(
        &remote_s,
        "tools/call",
        json!({
            "name": "data_database_branch",
            "arguments": {"database_id": "db_main"}
        }),
    )
    .await;
    assert_eq!(refused["result"]["isError"], true);
    assert!(remote_s
        .tools()
        .iter()
        .any(|t| t["name"] == "data_database_branches_list"));
    assert!(remote_s
        .tools()
        .iter()
        .all(|t| t["name"] != "data_database_branch"));
}

#[tokio::test]
async fn flow_workflow_inspect_fetches_run_and_history() {
    let run_name = "orgs/o/projects/p/envs/e/workflows/wf_1/runs/run_1";
    let rec = Recorder::default();
    rec.replies.lock().unwrap().extend([
        (
            200,
            json!({
                "name": run_name,
                "state": "RUNNING"
            }),
        ),
        (
            200,
            json!({
                "events": [{"seq": 1, "type": "step.completed"}],
                "next_page_token": ""
            }),
        ),
    ]);
    let s = Server::remote(Some(Client::new(rec)));
    let r = call(
        &s,
        "tools/call",
        json!({
            "name": "flow_workflow_inspect",
            "arguments": {"name": run_name, "history_page_size": 25}
        }),
    )
    .await;
    assert_eq!(r["result"]["isError"], false, "{r}");
    assert_eq!(r["result"]["structuredContent"]["run"]["state"], "RUNNING");
    assert_eq!(
        r["result"]["structuredContent"]["summary"]["event_count"],
        1
    );
    assert_eq!(
        r["result"]["structuredContent"]["summary"]["protocol"]["invocation_schema"],
        "sylphx.workflows.invocation.v1"
    );
}

#[tokio::test]
async fn resources_and_templates_respect_remote_visibility() {
    let s = server(vec![]);
    let list = call(&s, "resources/list", json!({})).await;
    let uris: Vec<&str> = list["result"]["resources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["uri"].as_str().unwrap())
        .collect();
    assert!(uris.contains(&"sylphx://pillars"));
    assert!(uris.contains(&"sylphx://protocols/drop-in"));
    assert!(uris.contains(&"sylphx://pillars/compute"));
    assert!(uris.contains(&"sylphx://pillars/money"));

    let templates = call(&s, "resources/templates/list", json!({})).await;
    assert_eq!(
        templates["result"]["resourceTemplates"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let read = call(
        &s,
        "resources/read",
        json!({"uri": "sylphx://pillars/data"}),
    )
    .await;
    let body: Value =
        serde_json::from_str(read["result"]["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(body["sdk_entrypoint"], "sylphx.data");

    // Remote read-only hides secrets catalog entries from resources/read.
    let remote_s = remote(vec![]);
    let ok_whoami = call(
        &remote_s,
        "resources/read",
        json!({"uri": "sylphx://catalog/access.whoami"}),
    )
    .await;
    assert!(ok_whoami["result"]["contents"].is_array());
    let hidden_secret = call(
        &remote_s,
        "resources/read",
        json!({"uri": "sylphx://catalog/secrets.secrets.get"}),
    )
    .await;
    assert_eq!(hidden_secret["error"]["code"], -32002);
}

#[tokio::test]
async fn prompts_list_and_get_validate_arguments() {
    let s = server(vec![]);
    let list = call(&s, "prompts/list", json!({})).await;
    let prompts = list["result"]["prompts"].as_array().unwrap();
    assert_eq!(prompts.len(), 8);

    let rendered = call(
        &s,
        "prompts/get",
        json!({
            "name": "deploy_zero_config",
            "arguments": {"parent": "orgs/o/projects/p/envs/e"}
        }),
    )
    .await;
    let text = rendered["result"]["messages"][0]["content"]["text"]
        .as_str()
        .unwrap();
    assert!(text.contains("compute_deploy_zero_config"));
    assert!(text.contains("orgs/o/projects/p/envs/e"));

    let missing = call(
        &s,
        "prompts/get",
        json!({"name": "deploy_zero_config", "arguments": {}}),
    )
    .await;
    assert_eq!(missing["error"]["code"], -32602);
}
