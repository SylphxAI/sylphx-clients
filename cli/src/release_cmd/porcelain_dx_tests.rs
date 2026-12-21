//! Deterministic mock-transport tests for `sylphx deploy --prod`, `promote`,
//! `inspect`, and actionable recovery from `409`/`INVALID_STATE` conflicts.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};

use clap::Command;
use serde_json::json;
use sylphx::{Client, HttpRequest, HttpResponse, Transport};

use super::*;

const ENV: &str = "orgs/o1/projects/p1/envs/eprod";
const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

struct ScriptedTransport {
    handler: Arc<dyn Fn(HttpRequest) -> HttpResponse + Send + Sync>,
    seen: Arc<Mutex<Vec<(String, String)>>>,
}

impl ScriptedTransport {
    fn new(handler: impl Fn(HttpRequest) -> HttpResponse + Send + Sync + 'static) -> Self {
        Self {
            handler: Arc::new(handler),
            seen: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl Transport for ScriptedTransport {
    async fn send(&self, req: HttpRequest) -> Result<HttpResponse, sylphx::Error> {
        self.seen
            .lock()
            .unwrap()
            .push((req.method.to_owned(), req.path.clone()));
        Ok((self.handler)(req))
    }
}

fn json_resp(status: u16, body: Value) -> HttpResponse {
    HttpResponse {
        status,
        request_id: Some("req_test".into()),
        body: serde_json::to_vec(&body).unwrap(),
    }
}

#[test]
fn prod_flag_and_new_commands_parse_cleanly() {
    let mut root = Command::new("sylphx");
    for c in super::super::commands() {
        root = root.subcommand(c);
    }
    let m = root
        .clone()
        .try_get_matches_from(["sylphx", "deploy", "--prod", "--commit", SHA_A])
        .unwrap();
    let d = m.subcommand_matches("deploy").unwrap();
    assert!(d.get_flag("prod"));
    assert_eq!(d.get_one::<String>("commit").unwrap(), SHA_A);

    assert!(root
        .clone()
        .try_get_matches_from(["sylphx", "deploy", "--prod", "--env", ENV])
        .is_err());

    let pm = root
        .clone()
        .try_get_matches_from(["sylphx", "promote", "rel_123", "--prod"])
        .unwrap();
    let p = pm.subcommand_matches("promote").unwrap();
    assert!(p.get_flag("prod"));
    assert_eq!(p.get_one::<String>("target").unwrap(), "rel_123");

    let im = root
        .clone()
        .try_get_matches_from(["sylphx", "inspect", "rel_123", "--prod"])
        .unwrap();
    let i = im.subcommand_matches("inspect").unwrap();
    assert!(i.get_flag("prod"));
    assert_eq!(i.get_one::<String>("target").unwrap(), "rel_123");
}

#[test]
fn pick_production_env_selects_production_slug_or_unique_live_env() {
    let envs = vec![
        json!({"name": "orgs/o1/projects/p1/envs/estg", "spec": {"slug": "staging", "mode": "test"}}),
        json!({"name": ENV, "spec": {"slug": "production", "mode": "live"}}),
    ];
    assert_eq!(
        pick_production_env(&envs, "orgs/o1/projects/p1").unwrap(),
        ENV
    );

    let fallback = vec![
        json!({"name": "orgs/o1/projects/p1/envs/elive", "spec": {"slug": "main", "mode": "live"}}),
    ];
    assert_eq!(
        pick_production_env(&fallback, "orgs/o1/projects/p1").unwrap(),
        "orgs/o1/projects/p1/envs/elive"
    );
}

#[tokio::test]
async fn conflict_409_in_flight_same_commit_attaches_and_follows_to_live() {
    let rel = format!("{ENV}/releases/rel_active");
    let rel_clone = rel.clone();
    let transport = ScriptedTransport::new(move |req| {
        if req.path.ends_with("/releases:deploy") {
            json_resp(
                409,
                json!({"code": "INVALID_STATE", "detail": "release_in_flight"}),
            )
        } else if req.path.ends_with("/releases") {
            json_resp(
                200,
                json!({
                    "releases": [{
                        "name": rel_clone,
                        "source_sha": SHA_A,
                        "status": {"state": "rolling_out", "current_release": format!("{ENV}/releases/rel_prev")}
                    }]
                }),
            )
        } else {
            json_resp(
                200,
                json!({
                    "name": rel_clone,
                    "source_sha": SHA_A,
                    "status": {
                        "state": "live",
                        "current_release": rel_clone,
                        "served_hostnames": ["app.example.com"],
                        "member_statuses": [{
                            "workload": "web",
                            "observed_digest": "sha256:aaa",
                            "converged_cell_count": 1,
                            "cell_count": 1
                        }]
                    },
                    "services": [{"service_name": "web", "artifact_digest": "sha256:aaa", "source_sha": SHA_A}]
                }),
            )
        }
    });
    let client = Client::new(transport);
    deploy_or_recover(
        &client,
        ENV,
        SHA_A,
        json!({"parent": ENV, "commit": SHA_A}),
        Duration::from_secs(5),
        Duration::from_millis(5),
        Format::Table,
        false,
    )
    .await
    .expect("matching in-flight release must attach and succeed once live");
}

#[tokio::test]
async fn conflict_409_in_flight_different_commit_surfaces_release_id_and_live_url() {
    let rel_other = format!("{ENV}/releases/rel_other");
    let rel_live = format!("{ENV}/releases/rel_live");
    let rel_other_c = rel_other.clone();
    let rel_live_c = rel_live.clone();
    let transport = ScriptedTransport::new(move |req| {
        if req.path.ends_with("/releases:deploy") {
            json_resp(
                409,
                json!({"code": "INVALID_STATE", "detail": "release_in_flight"}),
            )
        } else if req.path.ends_with("/releases") {
            json_resp(
                200,
                json!({
                    "releases": [
                        {
                            "name": rel_other_c,
                            "source_sha": SHA_B,
                            "status": {"state": "rolling_out", "current_release": rel_live_c}
                        },
                        {
                            "name": rel_live_c,
                            "source_sha": SHA_A,
                            "status": {
                                "state": "live",
                                "current_release": rel_live_c,
                                "served_hostnames": ["prod.example.com"]
                            }
                        }
                    ]
                }),
            )
        } else {
            json_resp(404, json!({"code": "NOT_FOUND", "detail": "missing"}))
        }
    });
    let client = Client::new(transport);
    let err = deploy_or_recover(
        &client,
        ENV,
        SHA_A,
        json!({"parent": ENV, "commit": SHA_A}),
        Duration::from_secs(5),
        Duration::from_millis(5),
        Format::Table,
        false,
    )
    .await
    .unwrap_err();
    let Failure::Refused(msg) = err else {
        panic!("expected actionable Failure::Refused, got {err:?}");
    };
    assert!(msg.contains("rel_other"), "{msg}");
    assert!(msg.contains("rolling out"), "{msg}");
    assert!(msg.contains("rel_live"), "{msg}");
    assert!(msg.contains("https://prod.example.com"), "{msg}");
}

#[tokio::test]
async fn conflict_409_commit_not_fully_built_surfaces_build_attempt_ids_and_logs_hint() {
    let rel_live = format!("{ENV}/releases/rel_live");
    let rel_live_c = rel_live.clone();
    let transport = ScriptedTransport::new(move |req| {
        if req.path.ends_with("/releases:deploy") {
            json_resp(
                409,
                json!({"code": "INVALID_STATE", "detail": "commit_not_fully_built"}),
            )
        } else if req.path.ends_with("/build_attempts") {
            json_resp(
                200,
                json!({
                    "build_attempts": [{
                        "name": format!("{ENV}/build_attempts/bda_01fail"),
                        "service_slug": "api",
                        "state": "failed",
                        "reason": "build_failed"
                    }]
                }),
            )
        } else {
            json_resp(
                200,
                json!({
                    "releases": [{
                        "name": rel_live_c,
                        "status": {
                            "state": "live",
                            "current_release": rel_live_c,
                            "served_hostnames": ["api.example.com"]
                        }
                    }]
                }),
            )
        }
    });
    let client = Client::new(transport);
    let err = deploy_or_recover(
        &client,
        ENV,
        SHA_A,
        json!({"parent": ENV, "commit": SHA_A}),
        Duration::from_secs(5),
        Duration::from_millis(5),
        Format::Table,
        false,
    )
    .await
    .unwrap_err();
    let Failure::Refused(msg) = err else {
        panic!("expected Failure::Refused, got {err:?}");
    };
    assert!(msg.contains("bda_01fail"), "{msg}");
    assert!(msg.contains("sylphx build logs bda_01fail"), "{msg}");
    assert!(msg.contains("https://api.example.com"), "{msg}");
}

#[tokio::test]
async fn promote_release_extracts_source_sha_and_waits_through_active_build() {
    let deploy_calls = Arc::new(AtomicUsize::new(0));
    let calls_ref = Arc::clone(&deploy_calls);
    let src_rel = format!("{ENV}/releases/rel_stage");
    let prod_rel = format!("{ENV}/releases/rel_prod");
    let src_c = src_rel.clone();
    let prod_c = prod_rel.clone();
    let transport = ScriptedTransport::new(move |req| {
        if req.path.ends_with("/releases/rel_stage") {
            json_resp(200, json!({"name": src_c, "source_sha": SHA_A}))
        } else if req.path.ends_with("/releases:deploy") {
            let n = calls_ref.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                json_resp(
                    409,
                    json!({"code": "INVALID_STATE", "detail": "commit_not_fully_built"}),
                )
            } else {
                json_resp(200, json!({"done": true, "response": {"name": prod_c}}))
            }
        } else if req.path.ends_with("/build_attempts") {
            json_resp(
                200,
                json!({
                    "build_attempts": [{
                        "name": format!("{ENV}/build_attempts/bda_01run"),
                        "service_slug": "web",
                        "state": "building"
                    }]
                }),
            )
        } else {
            json_resp(
                200,
                json!({
                    "name": prod_c,
                    "source_sha": SHA_A,
                    "status": {
                        "state": "live",
                        "current_release": prod_c,
                        "served_hostnames": ["app.example.com"]
                    }
                }),
            )
        }
    });
    let client = Client::new(transport);
    super::super::promote::run_with(
        &client,
        ENV,
        Some("rel_stage"),
        false,
        Duration::from_secs(5),
        Duration::from_millis(5),
        Format::Table,
        false,
    )
    .await
    .expect("promote should wait for active build and succeed");
    assert_eq!(deploy_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn inspect_renders_convergence_served_urls_rollout_and_build_attempts() {
    let rel_name = format!("{ENV}/releases/rel_live");
    let rel_c = rel_name.clone();
    let transport = ScriptedTransport::new(move |req| {
        if req.path.ends_with("/releases/rel_live") {
            json_resp(
                200,
                json!({
                    "name": rel_c,
                    "source_sha": SHA_A,
                    "services": [{"service_name": "api", "artifact_digest": "sha256:aaa", "source_sha": SHA_A}],
                    "status": {
                        "state": "live",
                        "current_release": rel_c,
                        "served_hostnames": ["api.example.com"],
                        "member_statuses": [{
                            "workload": "api",
                            "observed_digest": "sha256:aaa",
                            "converged_cell_count": 1,
                            "cell_count": 1
                        }]
                    }
                }),
            )
        } else if req.path.contains("/rollouts/") {
            json_resp(
                200,
                json!({"name": format!("{ENV}/rollouts/rol_live"), "state": "succeeded"}),
            )
        } else {
            json_resp(
                200,
                json!({
                    "build_attempts": [{
                        "name": format!("{ENV}/build_attempts/bda_01ok"),
                        "service_slug": "api",
                        "state": "succeeded"
                    }]
                }),
            )
        }
    });
    let client = Client::new(transport);
    let rendered = super::super::inspect::run_with(&client, ENV, Some("rel_live"), Format::Table)
        .await
        .unwrap();
    assert!(rendered.contains("rel_live  live"), "{rendered}");
    assert!(rendered.contains("converged 1/1"), "{rendered}");
    assert!(rendered.contains("https://api.example.com"), "{rendered}");
    assert!(rendered.contains("rol_live"), "{rendered}");
    assert!(rendered.contains("bda_01ok"), "{rendered}");
}
