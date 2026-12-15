//! `sylphx deploy`, `sylphx status` and `sylphx rollback`: the linked
//! environment's Releases (Sylphx Release, `release.releases.*`).
//!
//! `deploy` asks for a new Release of a built commit (by default this
//! checkout's `HEAD`; `--redeploy` repeats the live Release's members) and
//! `rollback` for one carrying an earlier served Release's artifacts. Both
//! then follow the Release until it reaches the selected controller-live
//! milestone or ends: exit 0 at that milestone, exit 1 when it fails, is
//! rejected or superseded. `status` prints the live Release and, when a newer
//! one is in flight, that one too.

mod static_upload;

use std::io::IsTerminal;
use std::time::{Duration, Instant};

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};
use sylphx::Client;

use crate::context::{self, Link};
use crate::output::{self, Format};
use crate::{confirm, names, Failure};

/// How often a followed Release is read.
const POLL: Duration = Duration::from_secs(3);

fn env_arg() -> Arg {
    Arg::new("env")
        .long("env")
        .value_name("NAME")
        .help("orgs/{org}/projects/{project}/envs/{env}; default: the linked or key's environment")
}

fn follow_args(cmd: Command) -> Command {
    cmd.arg(
        Arg::new("timeout")
            .long("timeout")
            .value_name("SECONDS")
            .default_value("1800")
            .value_parser(clap::value_parser!(u64).range(1..))
            .help("Stop following the Release after this long (exit 1)"),
    )
}

fn deploy_command(name: &'static str, about: &'static str) -> Command {
    follow_args(
        Command::new(name)
            .about(about)
            .after_help("Managed resources in sylphx.toml: [resources.database], [resources.kv] and [resources.search] may omit tier and storage_gb for platform-managed sizing. Explicit sizing stays repository-owned intent. An explicit database tier uses the resource API's resize planner; omitting it never resizes an existing binding. Other resource kinds keep their own contracts.")
            .arg(env_arg())
            .arg(Arg::new("folder").value_name("DIR").conflicts_with_all(["dir", "commit", "redeploy"]).help("Upload a built static directory without Git (e.g. ./dist)"))
            .arg(Arg::new("dir").long("dir").value_name("PATH").conflicts_with_all(["commit", "redeploy"]).help("Upload a static directory instead of a commit"))
            .arg(
                Arg::new("commit")
                    .long("commit")
                    .value_name("SHA")
                    .conflicts_with("redeploy")
                    .help("The full commit SHA to deploy; it must be pushed and built"),
            )
            .arg(
                Arg::new("redeploy")
                    .long("redeploy")
                    .action(ArgAction::SetTrue)
                    .help("Deploy the live Release's artifacts again, nothing rebuilt"),
            )
            .arg(
                Arg::new("detect")
                    .long("detect")
                    .action(ArgAction::SetTrue)
                    .help("Show zero-config detected framework and runtime before deploying"),
            ),
    )
}

pub fn commands() -> [Command; 4] {
    [
        deploy_command(
            "up",
            "Deploy the linked environment (alias for deploy)",
        ),
        deploy_command(
            "deploy",
            "Deploy a static folder without Git or a built commit (default: HEAD), followed until live or failed",
        ),
        Command::new("status")
            .about("Show the linked environment's live Release and any newer one in flight")
            .arg(env_arg()),
        follow_args(
            Command::new("rollback")
                .about("Roll the linked environment back to the previous served artifacts (or --to), without a build")
                .arg(env_arg())
                .arg(
                    Arg::new("to")
                        .long("to")
                        .value_name("RELEASE")
                        .help("An earlier served Release (rel_… or its full name); default: the newest one that differs from the live Release"),
                ),
        ),
    ]
}

/// The environment the command acts on, as a full name of ids.
pub(crate) async fn environment(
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
    let cwd = std::env::current_dir().map_err(|e| e.to_string())?;
    let link = match context::default_link_for(&cwd, org).map_err(Failure::Usage)? {
        Some(l) => l,
        None => Link::from_whoami(&client.invoke("access.whoami", json!({})).await?),
    };
    if link.env.is_empty() {
        let hint = match crate::detect::detect_project(&cwd) {
            Some(d) => format!(
                "no environment linked (detected {} / {} on port {}): run `sylphx init --unclaimed --write-config` for instant zero-config setup, or `sylphx link --env …`, or pass --env",
                d.framework, d.runtime, d.port
            ),
            None => "no environment: pass --env, or run `sylphx link --env …` (or `sylphx init --unclaimed`)".to_owned(),
        };
        return Err(Failure::Usage(hint));
    }
    names::resolve(client, &link.env).await
}

fn head_commit() -> Result<String, Failure> {
    let out = std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|e| Failure::Usage(format!("git rev-parse HEAD: {e}; pass --commit SHA")))?;
    if !out.status.success() {
        return Err(Failure::Usage(
            "not a git checkout: pass --commit SHA or --redeploy".into(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn text<'v>(v: &'v Value, pointer: &str) -> &'v str {
    v.pointer(pointer)
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn short(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

fn human_state_label(state: &str) -> &str {
    match state.trim().to_ascii_lowercase().as_str() {
        "live" | "ready" | "active" | "succeeded" | "success" => "live",
        "rolling_out" | "deploying" | "promoting" => "rolling out",
        "building" => "building",
        "queued" | "pending" => "queued",
        "waiting" | "awaiting_checks" | "admission" => "waiting",
        "rejected" | "blocked" => "blocked",
        "failed" | "error" => "failed",
        "stalled" => "stalled",
        "rolled_back" => "rolled back",
        "superseded" => "superseded",
        "cancelled" | "canceled" | "withdrawn" => "cancelled",
        _ => state,
    }
}

/// Strip raw internal infrastructure tokens from any customer-facing CLI line.
fn sanitize_cli_copy(raw: &str) -> String {
    let mut out = raw.trim().to_string();
    for (needle, replacement) in [
        ("Knative Serving", "serverless runtime"),
        ("Knative", "runtime"),
        ("knative", "runtime"),
        ("HTTPRoute", "public route"),
        ("httproute", "public route"),
        ("canonical_default", "default deploy policy"),
        ("release_v2", "deployment"),
        ("ksvc", "service"),
    ] {
        out = out.replace(needle, replacement);
    }
    if let Some(rest) = out.strip_prefix("admission:") {
        out = rest.to_string();
    }
    out
}

/// Translate a Release state + optional machine reason code into a clear
/// plain-English explanation and actionable fix. Every non-live state gets a
/// human explanation (never "no reason recorded" or raw internal jargon).
fn humanize_reason(state: &str, raw_reason: &str) -> Option<(String, Option<&'static str>)> {
    let trimmed = raw_reason.trim();
    let lower = trimmed.to_ascii_lowercase();
    let lookup = lower.strip_prefix("admission:").unwrap_or(&lower);

    if !trimmed.is_empty() {
        if let Some(rest) = trimmed
            .strip_prefix("check_failed:")
            .or_else(|| trimmed.strip_prefix("admission:check_failed:"))
        {
            let check = sanitize_cli_copy(rest.split(':').next().unwrap_or(rest));
            return Some((
                format!("required check `{check}` did not pass"),
                Some("Fix the failing check and push, or re-run it and run `sylphx deploy --redeploy`."),
            ));
        }
        if let Some(rest) = trimmed.strip_prefix("auto_halt:") {
            let service = rest.rsplit(':').next().unwrap_or("");
            let msg = if !service.is_empty() && service != "unavailable" {
                format!(
                    "service `{}` became unavailable after traffic shifted",
                    sanitize_cli_copy(service)
                )
            } else {
                "the new version became unavailable after traffic shifted".to_string()
            };
            return Some((
                msg,
                Some("Check service logs (`sylphx logs`) and health check responses."),
            ));
        }

        let matched: Option<(&str, Option<&'static str>)> = match () {
            _ if lookup.starts_with("waiting_for_in_flight_release") => Some((
                "queued behind an earlier deployment that is still rolling out",
                Some("No action needed — starts automatically when the active rollout finishes."),
            )),
            _ if lookup.starts_with("no_required_checks") => Some((
                "waiting for required production checks on this commit",
                Some("Confirm your CI checks run on this branch, or review your environment deploy policy."),
            )),
            _ if lookup.starts_with("gitlab_requires_named_checks") => Some((
                "waiting for required GitLab pipeline checks on this commit",
                Some("Verify your GitLab pipeline checks ran on this commit, or update your deploy policy."),
            )),
            _ if lookup.starts_with("github_required_checks_unreadable") => Some((
                "could not read branch protection checks from GitHub",
                Some("Reconnect the GitHub integration with repository read permissions, then redeploy."),
            )),
            _ if lookup.starts_with("admission_deadline_exceeded") => Some((
                "required checks did not finish before the deploy deadline",
                Some("Confirm your required CI workflows ran on this commit, then redeploy."),
            )),
            _ if lookup.starts_with("awaiting_trunk_proof") => Some((
                "waiting for branch verification checks to pass on this commit",
                Some("Ensure your verification workflow ran on the tracked branch and succeeded."),
            )),
            _ if lookup.starts_with("awaiting_post_merge") => Some((
                "waiting for post-merge verification checks to pass on this commit",
                Some("Ensure your post-merge workflow ran on this commit and succeeded."),
            )),
            _ if lookup == "admission" => Some((
                "waiting for required CI checks to pass on this commit",
                Some("No action needed — rolls out automatically when checks pass."),
            )),
            _ if lookup.starts_with("revision_failed") => Some((
                "the new version started but failed its health check (previous version still serving)",
                Some("Check service logs (`sylphx logs`) and verify your health check endpoint returns HTTP 200."),
            )),
            _ if lookup.starts_with("rollout_deadline_exceeded") => Some((
                "the new version did not become ready in time (previous version still serving)",
                Some("Check service logs, startup time, and health check path."),
            )),
            _ if lookup.starts_with("render_failed") => Some((
                "service configuration could not be resolved (missing variable or secret)",
                Some("Add the missing secret (`sylphx env set`) or fix `sylphx.toml`."),
            )),
            _ if lookup.starts_with("destructive_expand_migration") => Some((
                "a destructive database migration would run before the new version is live",
                Some("Move DROP/RENAME SQL into a migration marked `-- sylphx:contract`."),
            )),
            _ if lookup.starts_with("migration_failed:deadline") => Some((
                "database migration timed out (previous version still serving)",
                Some("Split long backfills into batches or raise `[database.migrations] timeout` in `sylphx.toml`."),
            )),
            _ if lookup.starts_with("migration_failed") => Some((
                "database migration exited with an error (previous version still serving)",
                Some("Check migration logs, push a fix, or retry once resolved."),
            )),
            _ if lookup.starts_with("migration_waiting") => Some((
                "waiting for the environment database to finish provisioning",
                Some("No action needed — deployment continues automatically once ready."),
            )),
            _ if lookup.starts_with("database_unprovisioned") => Some((
                "the environment database did not become ready in time",
                Some("Check the database status in this environment, then redeploy."),
            )),
            _ if lookup.starts_with("apply_failed") => Some((
                "a declared resource in `sylphx.toml` could not be applied",
                Some("Fix the resource declaration in `sylphx.toml` and push."),
            )),
            _ if lookup.starts_with("public_route_unready") => Some((
                "the public URL did not pass its readiness check",
                Some("Confirm your public health path returns HTTP 200 before redeploying."),
            )),
            _ if lookup.starts_with("route_not_applied") => Some((
                "traffic routing could not switch to the new version",
                Some("Check environment domains and service port configuration, then redeploy."),
            )),
            _ if lookup.starts_with("canary_regressed") => Some((
                "rolled back automatically after error rate or latency spiked",
                Some("Inspect logs and metrics for the new version, fix the regression, and push."),
            )),
            _ if lookup.starts_with("rollout_stalled") || lookup.starts_with("stalled_deadline") => Some((
                "rollout stalled while shifting traffic to the new version",
                Some("Check `sylphx status` and `sylphx logs` before redeploying."),
            )),
            _ if lookup.starts_with("environment_not_provisioned") => Some((
                "this environment is not ready to accept deployments yet",
                Some("Wait a moment for environment setup to finish and retry."),
            )),
            _ if lookup.starts_with("environment_retired") => Some((
                "cancelled because this environment was removed",
                None,
            )),
            _ if lookup.starts_with("superseded") => Some((
                "replaced by a newer deployment to this environment",
                None,
            )),
            _ if lookup.starts_with("fence_lost") => Some((
                "stopped safely because another environment change took precedence",
                Some("Check `sylphx status` before starting another deployment."),
            )),
            _ if lookup.starts_with("reason_unavailable") => Some((
                "detailed failure information requires authenticated project access",
                Some("Open this deployment in the Sylphx console with project access."),
            )),
            _ => None,
        };

        if let Some((msg, fix)) = matched {
            return Some((msg.to_string(), fix));
        }
        return Some((sanitize_cli_copy(trimmed), None));
    }

    match state.trim().to_ascii_lowercase().as_str() {
        "live" | "ready" | "active" | "succeeded" | "success" | "" => None,
        "rolling_out" | "deploying" | "promoting" => Some((
            "starting new version and verifying health checks".to_string(),
            None,
        )),
        "building" => Some(("building application image from source".to_string(), None)),
        "queued" | "pending" => Some(("queued to start build and rollout".to_string(), None)),
        "waiting" | "awaiting_checks" | "admission" => Some((
            "waiting for required checks or an active rollout to finish".to_string(),
            None,
        )),
        "rejected" | "blocked" => Some((
            "blocked before rollout by a deploy check or policy".to_string(),
            Some("Check commit checks and `sylphx status` for details."),
        )),
        "superseded" => Some((
            "replaced by a newer deployment to this environment".to_string(),
            None,
        )),
        "stalled" => Some((
            "rollout did not finish health checks in time".to_string(),
            Some("Inspect service logs with `sylphx logs`."),
        )),
        "rolled_back" => Some((
            "traffic was restored to the previous healthy version".to_string(),
            None,
        )),
        "cancelled" | "canceled" | "withdrawn" => {
            Some(("cancelled before going live".to_string(), None))
        }
        _ => Some((
            "deployment did not complete".to_string(),
            Some("Inspect service logs with `sylphx logs` or open the deployment in the console."),
        )),
    }
}

/// One Release as lines: its id, state, human reason/fix and each service's artifact.
fn describe(release: &Value) -> String {
    let state = text(release, "/status/state");
    let mut out = format!(
        "{}  {}",
        short(text(release, "/name")),
        human_state_label(state)
    );
    let raw_reason = text(release, "/status/reason");
    if let Some((reason, fix)) = humanize_reason(state, raw_reason) {
        out.push_str(&format!("  ({reason})"));
        if let Some(fix) = fix {
            out.push_str(&format!("\n  fix: {fix}"));
        }
    }
    if release["projection_incomplete"] == true {
        out.push_str("\n  Some inputs or serving observations are unavailable; lifecycle is not a traffic check.");
    }
    for service in release
        .get("services")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let source = text(service, "/source_sha");
        out.push_str(&format!(
            "\n  {}  {}  {}",
            text(service, "/service_name"),
            text(service, "/artifact_digest"),
            if source.is_empty() {
                "source unknown"
            } else {
                source
            }
        ));
    }
    if text(release, "/status/state") == "live"
        && text(release, "/status/current_release") == text(release, "/name")
    {
        for host in release
            .pointer("/status/served_hostnames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            out.push_str(&format!("\n  https://{host}"));
        }
    }
    out
}

fn print(release: &Value, format: Format) {
    if format == Format::Table {
        println!("{}", describe(release));
    } else {
        println!("{}", output::render(release, format));
    }
}

/// Follows `name` to the selected controller-live milestone (Ok) or failure.
async fn follow(
    client: &Client,
    name: &str,
    timeout: Duration,
    format: Format,
) -> Result<(), Failure> {
    let tty = std::io::stderr().is_terminal();
    let started = Instant::now();
    loop {
        let release = client
            .invoke("release.releases.get", json!({"name": name}))
            .await?;
        let state = text(&release, "/status/state");
        let current = text(&release, "/status/current_release") == name;
        let ended = matches!(state, "failed" | "rejected" | "superseded");
        if (state == "live" && current) || ended {
            if tty {
                eprint!("\r");
            }
            print(&release, format);
            return if ended {
                let raw_reason = text(&release, "/status/reason");
                let (human, fix) = humanize_reason(state, raw_reason).unwrap_or_else(|| {
                    (
                        "deployment did not complete".to_string(),
                        Some("Inspect service logs with `sylphx logs`."),
                    )
                });
                let code_note = if !raw_reason.is_empty()
                    && !raw_reason.starts_with("admission:")
                    && sanitize_cli_copy(raw_reason) == raw_reason.trim()
                {
                    format!(" [{raw_reason}]")
                } else {
                    String::new()
                };
                let fix_note = fix.map(|f| format!(" {f}")).unwrap_or_default();
                Err(Failure::Refused(format!(
                    "{} {}: {human}{code_note}.{fix_note}",
                    short(name),
                    human_state_label(state),
                )))
            } else {
                Ok(())
            };
        }
        if started.elapsed() >= timeout {
            return Err(Failure::Refused(format!(
                "{} is still {} after {}s; follow it with `sylphx status`",
                short(name),
                human_state_label(state),
                timeout.as_secs()
            )));
        }
        if tty {
            eprint!("\r{} {}…", short(name), human_state_label(state));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The Release a write's done Operation answers.
fn written(op: &Value) -> Result<String, Failure> {
    op.pointer("/response/name")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| Failure::Refused("the answer names no Release".into()))
}

/// The initial unfiltered page carries the authoritative environment pointer
/// on each record; neither the newest record's identity nor state selects live.
fn current_release(page: &Value) -> &str {
    text(page, "/releases/0/status/current_release")
}

fn render_status(
    live: Option<&Value>,
    newest: Option<&Value>,
    current: &str,
    format: Format,
) -> String {
    let newer = newest.filter(|n| text(n, "/name") != current);
    match format {
        Format::Name => [live, newer]
            .into_iter()
            .flatten()
            .filter_map(|release| release.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Format::Table => {
            let summary = match live {
                Some(release) => format!("live: {}", describe(release)),
                None => "live: none".to_owned(),
            };
            match newer {
                Some(release) => format!("{summary}\nnewest: {}", describe(release)),
                None => summary,
            }
        }
        Format::Json | Format::Yaml => {
            output::render(&json!({"live": live, "newest": newest}), format)
        }
    }
}

pub async fn run(
    client: &Client,
    verb: &str,
    sub: &ArgMatches,
    org: Option<&str>,
    format: Format,
    yes: bool,
    no_wait: bool,
) -> Result<(), Failure> {
    let env = environment(client, sub, org).await?;
    if verb == "status" {
        let page = client
            .invoke(
                "release.releases.list",
                json!({"parent": env, "page_size": 1}),
            )
            .await?;
        let current = current_release(&page).to_owned();
        let newest = page.pointer("/releases/0").cloned();
        let live = if current.is_empty() {
            None
        } else {
            Some(
                client
                    .invoke("release.releases.get", json!({"name": current}))
                    .await?,
            )
        };
        let rendered = render_status(live.as_ref(), newest.as_ref(), &current, format);
        if !rendered.is_empty() {
            println!("{rendered}");
        }
        return Ok(());
    }
    if matches!(verb, "deploy" | "up") && sub.get_flag("detect") {
        if let Ok(cwd) = std::env::current_dir() {
            if let Some(d) = crate::detect::detect_project(&cwd) {
                eprintln!(
                    "detected {} ({}) service={} port={} health={}",
                    d.framework, d.runtime, d.service_name, d.port, d.healthcheck_path
                );
            }
        }
    }
    let op = if matches!(verb, "deploy" | "up") {
        let request = if let Some(dir) = sub
            .get_one::<String>("folder")
            .or_else(|| sub.get_one::<String>("dir"))
        {
            let digest = static_upload::upload(client, &env, dir.as_ref()).await?;
            json!({"parent": env, "static_manifest_digest": digest})
        } else {
            let commit = match sub.get_one::<String>("commit") {
                Some(c) => c.clone(),
                None if sub.get_flag("redeploy") => String::new(),
                None => head_commit()?,
            };
            json!({"parent": env, "commit": commit})
        };
        client.invoke("release.releases.deploy", request).await?
    } else {
        let to = match sub.get_one::<String>("to") {
            Some(to) if to.starts_with("orgs/") => names::resolve(client, to).await?,
            Some(to) => format!("{env}/releases/{to}"),
            None => String::new(),
        };
        if !yes {
            confirm(&format!(
                "Roll {} back to {}?",
                short(&env),
                if to.is_empty() {
                    "the previous served Release"
                } else {
                    short(&to)
                }
            ))?;
        }
        client
            .invoke(
                "release.releases.rollback",
                json!({"parent": env, "release": to}),
            )
            .await?
    };
    let name = written(&op)?;
    if no_wait {
        print(op.get("response").unwrap_or(&op), format);
        return Ok(());
    }
    let timeout = Duration::from_secs(*sub.get_one::<u64>("timeout").expect("defaulted"));
    follow(client, &name, timeout, format).await
}

#[cfg(test)]
mod tests;
