//! `sylphx promote [RELEASE_OR_SHA] [--prod | --env ...]`: promote a built
//! commit or an existing Release's immutable `source_sha` to an environment.

use std::time::Duration;

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::json;
use sylphx::{Client, Transport};

use super::porcelain_dx::{deploy_or_recover, is_full_sha, prod_arg, resolve_environment};
use super::{env_arg, follow_args, head_commit, short, text, POLL};
use crate::output::Format;
use crate::{names, Failure};

pub(super) fn command() -> Command {
    follow_args(
        Command::new("promote")
            .about(
                "Promote a built commit or Release to an environment (default: linked, or --prod)",
            )
            .arg(env_arg())
            .arg(prod_arg())
            .arg(
                Arg::new("target")
                    .value_name("RELEASE_OR_SHA")
                    .help("Release id (rel_… or full name) or 40-char commit SHA; default: HEAD"),
            )
            .arg(
                Arg::new("redeploy")
                    .long("redeploy")
                    .action(ArgAction::SetTrue)
                    .conflicts_with("target")
                    .help("Re-promote the live Release's artifacts without rebuilding"),
            ),
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_with<T: Transport>(
    client: &Client<T>,
    env: &str,
    target: Option<&str>,
    redeploy: bool,
    timeout: Duration,
    poll: Duration,
    format: Format,
    no_wait: bool,
) -> Result<(), Failure> {
    let commit = if redeploy {
        String::new()
    } else if let Some(raw) = target.map(str::trim).filter(|s| !s.is_empty()) {
        if is_full_sha(raw) {
            raw.to_ascii_lowercase()
        } else {
            let release_name = if raw.starts_with("orgs/") {
                raw.to_owned()
            } else {
                format!("{env}/releases/{raw}")
            };
            let source = client
                .invoke("release.releases.get", json!({"name": release_name}))
                .await?;
            let sha = text(&source, "/source_sha").trim().to_ascii_lowercase();
            if !is_full_sha(&sha) {
                return Err(Failure::Refused(format!(
                    "release {} has no 40-character source_sha to promote",
                    short(&release_name)
                )));
            }
            eprintln!(
                "promoting {} ({}) to {}…",
                short(&release_name),
                &sha[..12],
                short(env)
            );
            sha
        }
    } else {
        head_commit()?
    };
    let request = json!({"parent": env, "commit": commit});
    deploy_or_recover(
        client, env, &commit, request, timeout, poll, format, no_wait,
    )
    .await
}

pub(super) async fn run(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
    format: Format,
    no_wait: bool,
) -> Result<(), Failure> {
    let env = resolve_environment(client, sub, org).await?;
    let target = match sub.get_one::<String>("target") {
        Some(t) if t.starts_with("orgs/") => Some(names::resolve(client, t).await?),
        Some(t) => Some(t.clone()),
        None => None,
    };
    let timeout = Duration::from_secs(*sub.get_one::<u64>("timeout").expect("defaulted"));
    run_with(
        client,
        &env,
        target.as_deref(),
        sub.get_flag("redeploy"),
        timeout,
        POLL,
        format,
        no_wait,
    )
    .await
}
