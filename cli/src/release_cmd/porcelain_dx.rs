//! Seamless `sylphx deploy --prod`, `sylphx promote`, and actionable recovery
//! from `409`/`INVALID_STATE` deploy conflicts.

use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, ArgMatches};
use serde_json::{json, Value};
use sylphx::{Client, Error, Transport};

use super::{
    current_release, follow_with_poll, head_commit, human_state_label, print, short, static_upload,
    text, written, POLL,
};
use crate::context::{self, Link};
use crate::output::Format;
use crate::{names, Failure};

pub(super) fn prod_arg() -> Arg {
    Arg::new("prod")
        .long("prod")
        .action(ArgAction::SetTrue)
        .conflicts_with("env")
        .help("Target the linked project's production environment")
}

pub(super) fn is_full_sha(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn member_convergence_suffix(release: &Value, svc_name: &str) -> String {
    release
        .pointer("/status/member_statuses")
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|m| text(m, "/workload") == svc_name))
        .map(|m| {
            format!(
                "  converged {}/{}",
                m.get("converged_cell_count")
                    .and_then(Value::as_i64)
                    .unwrap_or(0),
                m.get("cell_count").and_then(Value::as_i64).unwrap_or(0)
            )
        })
        .unwrap_or_default()
}

pub(super) fn pick_production_env(envs: &[Value], project: &str) -> Result<String, Failure> {
    let pick = |pred: fn(&Value) -> bool| -> Option<&str> {
        envs.iter()
            .find(|e| pred(e))
            .and_then(|e| e.get("name").and_then(Value::as_str))
    };
    if let Some(name) =
        pick(|e| e.pointer("/spec/slug").and_then(Value::as_str) == Some("production"))
            .or_else(|| pick(|e| e.pointer("/spec/slug").and_then(Value::as_str) == Some("prod")))
    {
        return Ok(name.to_owned());
    }
    let live: Vec<&str> = envs
        .iter()
        .filter(|e| e.pointer("/spec/mode").and_then(Value::as_str) == Some("live"))
        .filter_map(|e| e.get("name").and_then(Value::as_str))
        .collect();
    if let [only] = live.as_slice() {
        return Ok((*only).to_owned());
    }
    Err(Failure::Usage(format!(
        "no unique production environment found under {project}; pass --env orgs/.../envs/..."
    )))
}

async fn resolve_prod_environment<T: Transport>(
    client: &Client<T>,
    org: Option<&str>,
) -> Result<String, Failure> {
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let link = match context::default_link_for(&cwd, org).map_err(Failure::Usage)? {
        Some(l) => l,
        None => Link::from_whoami(&client.invoke("access.whoami", json!({})).await?),
    };
    let project = link
        .at(2)
        .filter(|p| p.contains("/projects/"))
        .ok_or_else(|| {
            Failure::Usage(
                "no project linked for --prod: run `sylphx link --project …` or pass --env".into(),
            )
        })?
        .to_owned();
    let page = client
        .invoke("access.envs.list", json!({"parent": project}))
        .await?;
    let envs = page
        .get("envs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    pick_production_env(envs, &project)
}

/// Resolve the target environment from `--env`, `--prod`, linked checkout, or whoami.
pub(super) async fn resolve_environment(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
) -> Result<String, Failure> {
    if let Some(given) = sub.get_one::<String>("env") {
        if !given.starts_with("orgs/") {
            return Err(Failure::Usage(
                "--env: a full name, orgs/{org}/projects/{project}/envs/{env}".into(),
            ));
        }
        return names::resolve(client, given).await;
    }
    if sub.try_contains_id("prod").unwrap_or(false) && sub.get_flag("prod") {
        return resolve_prod_environment(client, org).await;
    }
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let link = match context::default_link_for(&cwd, org).map_err(Failure::Usage)? {
        Some(l) => l,
        None => Link::from_whoami(&client.invoke("access.whoami", json!({})).await?),
    };
    if link.env.is_empty() {
        let hint = match crate::detect::detect_project(&cwd) {
            Some(d) => format!(
                "no environment linked (detected {} / {} on port {}): run `sylphx init --unclaimed --write-config` for instant zero-config setup, or `sylphx link --env …`, or pass --env / --prod",
                d.framework, d.runtime, d.port
            ),
            None => "no environment: pass --env or --prod, or run `sylphx link --env …` (or `sylphx init --unclaimed`)".to_owned(),
        };
        return Err(Failure::Usage(hint));
    }
    names::resolve(client, &link.env).await
}

fn live_urls(release: &Value) -> Vec<String> {
    release
        .pointer("/status/served_hostnames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|h| !h.is_empty())
        .map(|h| format!("https://{h}"))
        .collect()
}

fn format_live_context(live: Option<&Value>) -> String {
    let Some(live) = live else {
        return String::new();
    };
    let id = short(text(live, "/name"));
    if id.is_empty() {
        return String::new();
    }
    let urls = live_urls(live);
    if urls.is_empty() {
        format!("\n  live: {id}")
    } else {
        format!("\n  live: {id}  {}", urls.join(", "))
    }
}

pub(super) fn format_build_attempts(attempts: &[Value]) -> String {
    if attempts.is_empty() {
        return String::new();
    }
    let lines: Vec<String> = attempts
        .iter()
        .map(|a| {
            let id = short(text(a, "/name"));
            let svc = text(a, "/service_slug");
            let state = text(a, "/state");
            let reason = text(a, "/reason");
            let suffix = if reason.is_empty() {
                String::new()
            } else {
                format!(" ({reason})")
            };
            format!(
                "  {}  {}  {}{suffix}",
                if svc.is_empty() { "service" } else { svc },
                id,
                if state.is_empty() { "unknown" } else { state }
            )
        })
        .collect();
    format!("\n{}", lines.join("\n"))
}

fn first_build_logs_hint(attempts: &[Value]) -> String {
    attempts
        .iter()
        .find(|a| matches!(text(a, "/state"), "failed" | "building" | "queued"))
        .or_else(|| attempts.first())
        .map(|a| format!("\n  logs: sylphx build logs {}", short(text(a, "/name"))))
        .unwrap_or_default()
}

async fn fetch_live_release<T: Transport>(
    client: &Client<T>,
    env: &str,
) -> (Option<Value>, Vec<Value>) {
    let Ok(page) = client
        .invoke(
            "release.releases.list",
            json!({"parent": env, "page_size": 5}),
        )
        .await
    else {
        return (None, Vec::new());
    };
    let current = current_release(&page).to_owned();
    let releases = page
        .get("releases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let live = if current.is_empty() {
        None
    } else if let Some(found) = releases.iter().find(|r| text(r, "/name") == current) {
        Some(found.clone())
    } else {
        client
            .invoke("release.releases.get", json!({"name": current}))
            .await
            .ok()
    };
    (live, releases)
}

pub(super) async fn fetch_build_attempts<T: Transport>(
    client: &Client<T>,
    env: &str,
    commit: &str,
) -> Vec<Value> {
    if !is_full_sha(commit) {
        return Vec::new();
    }
    client
        .invoke(
            "release.build_attempts.list",
            json!({"parent": env, "commit": commit}),
        )
        .await
        .ok()
        .and_then(|p| p.get("build_attempts").and_then(Value::as_array).cloned())
        .unwrap_or_default()
}

fn is_conflict_state_error(err: &Error) -> Option<(&str, &str)> {
    match err {
        Error::Api {
            status,
            code,
            detail,
            ..
        } if matches!(*status, 400 | 409)
            && matches!(
                code.as_str(),
                "INVALID_STATE" | "FAILED_PRECONDITION" | "CONFLICT" | "ABORTED"
            ) =>
        {
            Some((code.as_str(), detail.as_str()))
        }
        _ => None,
    }
}

/// Submit a deploy and either follow it cleanly or turn `409`/`INVALID_STATE`
/// conflicts into actionable release/build diagnostics (never a dead-end `409`).
#[allow(clippy::too_many_arguments)]
pub(super) async fn deploy_or_recover<T: Transport>(
    client: &Client<T>,
    env: &str,
    requested_commit: &str,
    request: Value,
    timeout: Duration,
    poll: Duration,
    format: Format,
    no_wait: bool,
) -> Result<(), Failure> {
    let started = Instant::now();
    loop {
        match client
            .invoke("release.releases.deploy", request.clone())
            .await
        {
            Ok(op) => {
                let name = written(&op)?;
                if no_wait {
                    print(op.get("response").unwrap_or(&op), format);
                    return Ok(());
                }
                let rem = timeout
                    .saturating_sub(started.elapsed())
                    .max(Duration::from_secs(1));
                return follow_with_poll(client, &name, rem, poll, format).await;
            }
            Err(err) => {
                let Some((_, detail)) = is_conflict_state_error(&err) else {
                    return Err(err.into());
                };
                if detail.contains("release_in_flight") {
                    let (live, releases) = fetch_live_release(client, env).await;
                    if let Some(in_flight) = releases
                        .iter()
                        .find(|r| matches!(text(r, "/status/state"), "pending" | "rolling_out"))
                    {
                        let name = text(in_flight, "/name");
                        let sha = text(in_flight, "/source_sha");
                        let state = human_state_label(text(in_flight, "/status/state"));
                        let same = requested_commit.is_empty()
                            || sha.eq_ignore_ascii_case(requested_commit);
                        if same && !no_wait && !name.is_empty() {
                            eprintln!(
                                "{} ({state}) is already in flight — following rollout…",
                                short(name)
                            );
                            let rem = timeout
                                .saturating_sub(started.elapsed())
                                .max(Duration::from_secs(1));
                            return follow_with_poll(client, name, rem, poll, format).await;
                        }
                        let live_note = format_live_context(live.as_ref());
                        let sha_short: String = sha.chars().take(12).collect();
                        return Err(Failure::Refused(format!(
                            "release {} is already {state} (commit {}){live_note}\n  inspect: sylphx inspect {}",
                            short(name),
                            if sha_short.is_empty() { "unknown" } else { &sha_short },
                            short(name),
                        )));
                    }
                    let live_note = format_live_context(live.as_ref());
                    return Err(Failure::Refused(format!(
                        "a release is already in flight in {}{live_note}\n  inspect: sylphx status",
                        short(env)
                    )));
                }
                if detail.contains("commit_not_fully_built") {
                    let attempts = fetch_build_attempts(client, env, requested_commit).await;
                    let any_failed = attempts
                        .iter()
                        .any(|a| matches!(text(a, "/state"), "failed" | "cancelled"));
                    let any_running = attempts
                        .iter()
                        .any(|a| matches!(text(a, "/state"), "queued" | "building"));
                    if !no_wait && any_running && !any_failed && started.elapsed() < timeout {
                        let summary: Vec<String> = attempts
                            .iter()
                            .map(|a| {
                                format!(
                                    "{}={} ({})",
                                    text(a, "/service_slug"),
                                    text(a, "/state"),
                                    short(text(a, "/name"))
                                )
                            })
                            .collect();
                        eprintln!("waiting for builds: {}", summary.join(", "));
                        tokio::time::sleep(poll).await;
                        continue;
                    }
                    let (live, _) = fetch_live_release(client, env).await;
                    let live_note = format_live_context(live.as_ref());
                    let builds_note = format_build_attempts(&attempts);
                    let logs_hint = first_build_logs_hint(&attempts);
                    let sha_short: String = requested_commit.chars().take(12).collect();
                    return Err(Failure::Refused(format!(
                        "commit {} is not built yet in {}{builds_note}{logs_hint}{live_note}",
                        if sha_short.is_empty() {
                            "HEAD"
                        } else {
                            &sha_short
                        },
                        short(env),
                    )));
                }
                let (live, _) = fetch_live_release(client, env).await;
                let live_note = format_live_context(live.as_ref());
                return Err(Failure::Refused(format!(
                    "deploy refused ({detail}){live_note}\n  inspect: sylphx inspect"
                )));
            }
        }
    }
}

pub(super) async fn run_deploy(
    client: &Client,
    env: &str,
    sub: &ArgMatches,
    format: Format,
    no_wait: bool,
) -> Result<(), Failure> {
    if sub.get_flag("detect") {
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(d) = crate::detect::detect_project(&cwd) {
                eprintln!(
                    "detected {} ({}) service={} port={} health={}",
                    d.framework, d.runtime, d.service_name, d.port, d.healthcheck_path
                );
            }
        }
    }
    let (requested_commit, request) = if let Some(dir) = sub
        .get_one::<String>("folder")
        .or_else(|| sub.get_one::<String>("dir"))
    {
        let digest = static_upload::upload(client, env, dir.as_ref()).await?;
        (
            String::new(),
            json!({"parent": env, "static_manifest_digest": digest}),
        )
    } else {
        let commit = match sub.get_one::<String>("commit") {
            Some(c) => c.clone(),
            None if sub.get_flag("redeploy") => String::new(),
            None => head_commit()?,
        };
        (commit.clone(), json!({"parent": env, "commit": commit}))
    };
    let timeout = Duration::from_secs(*sub.get_one::<u64>("timeout").expect("defaulted"));
    deploy_or_recover(
        client,
        env,
        &requested_commit,
        request,
        timeout,
        POLL,
        format,
        no_wait,
    )
    .await
}

#[cfg(test)]
#[path = "porcelain_dx_tests.rs"]
mod tests;
