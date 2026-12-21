//! `sylphx inspect [RELEASE] [--prod | --env ...]`: inspect a Release's phase,
//! member convergence, live served URLs, rollout waves, and build attempts.

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};
use sylphx::{Client, Transport};

use super::porcelain_dx::{
    fetch_build_attempts, format_build_attempts, prod_arg, resolve_environment,
};
use super::{current_release, describe, env_arg, human_state_label, humanize_reason, short, text};
use crate::output::{self, Format};
use crate::{names, Failure};

pub(super) fn command() -> Command {
    Command::new("inspect")
        .about("Inspect a Release's phase, member convergence, served URLs, rollout waves, and build attempts")
        .arg(env_arg())
        .arg(prod_arg())
        .arg(
            Arg::new("target")
                .value_name("RELEASE")
                .help("Release id (rel_… or full name); default: newest or live Release of the environment"),
        )
}

fn rollout_name_for_release(release_name: &str) -> Option<String> {
    let (parent, rel_id) = release_name.rsplit_once("/releases/")?;
    let rol_id = rel_id
        .strip_prefix("rel_")
        .map(|rest| format!("rol_{rest}"))
        .unwrap_or_else(|| rel_id.to_owned());
    Some(format!("{parent}/rollouts/{rol_id}"))
}

pub(super) fn render_inspect(
    release: &Value,
    rollout: Option<&Value>,
    attempts: &[Value],
    format: Format,
) -> String {
    match format {
        Format::Name => text(release, "/name").to_owned(),
        Format::Json | Format::Yaml => output::render(
            &json!({"release": release, "rollout": rollout, "build_attempts": attempts}),
            format,
        ),
        Format::Table => {
            let mut out = describe(release);
            let sha = text(release, "/source_sha");
            if !sha.is_empty() {
                out.push_str(&format!("\n  commit: {sha}"));
            }
            let current = text(release, "/status/current_release");
            if !current.is_empty() {
                let marker = if current == text(release, "/name") {
                    "yes"
                } else {
                    short(current)
                };
                out.push_str(&format!("\n  current_live: {marker}"));
            }
            if let Some(rollout) = rollout {
                let rstate = text(rollout, "/state");
                let halt = text(rollout, "/halt_reason");
                if !rstate.is_empty() {
                    let mut line = format!(
                        "\n  rollout: {} ({})",
                        short(text(rollout, "/name")),
                        human_state_label(rstate)
                    );
                    if !halt.is_empty() {
                        if let Some((human, _)) = humanize_reason(rstate, halt) {
                            line.push_str(&format!(" — {human}"));
                        }
                    }
                    out.push_str(&line);
                }
            }
            if !attempts.is_empty() {
                out.push_str("\n  builds:");
                out.push_str(&format_build_attempts(attempts));
            }
            out
        }
    }
}

pub(super) async fn run_with<T: Transport>(
    client: &Client<T>,
    env: &str,
    target: Option<&str>,
    format: Format,
) -> Result<String, Failure> {
    let release_name = match target.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) if raw.starts_with("orgs/") => raw.to_owned(),
        Some(raw) => format!("{env}/releases/{raw}"),
        None => {
            let page = client
                .invoke(
                    "release.releases.list",
                    json!({"parent": env, "page_size": 1}),
                )
                .await?;
            let newest = text(&page, "/releases/0/name");
            let current = current_release(&page);
            if !newest.is_empty() {
                newest.to_owned()
            } else if !current.is_empty() {
                current.to_owned()
            } else {
                return Err(Failure::Refused(format!(
                    "no releases found in {}",
                    short(env)
                )));
            }
        }
    };
    let release = client
        .invoke("release.releases.get", json!({"name": release_name}))
        .await?;
    let rollout = match rollout_name_for_release(&release_name) {
        Some(rname) => client
            .invoke("release.rollouts.get", json!({"name": rname}))
            .await
            .ok(),
        None => None,
    };
    let sha = text(&release, "/source_sha");
    let attempts = fetch_build_attempts(client, env, sha).await;
    Ok(render_inspect(
        &release,
        rollout.as_ref(),
        &attempts,
        format,
    ))
}

pub(super) async fn run(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
    format: Format,
) -> Result<(), Failure> {
    let env = resolve_environment(client, sub, org).await?;
    let target = match sub.get_one::<String>("target") {
        Some(t) if t.starts_with("orgs/") => Some(names::resolve(client, t).await?),
        Some(t) => Some(t.clone()),
        None => None,
    };
    let rendered = run_with(client, &env, target.as_deref(), format).await?;
    if !rendered.is_empty() {
        println!("{rendered}");
    }
    Ok(())
}
