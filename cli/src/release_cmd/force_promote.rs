//! `sylphx release force-promote <commit-or-release> --reason "<reason>" [--env <env>]`:
//! records an audited break-glass operator admission (`release.releases.force_promote`,
//! requiring `release:admin`) and optionally follows the Release if already minted.

use std::time::Duration;

use clap::{Arg, ArgMatches, Command};
use serde_json::{json, Value};
use sylphx::Client;

use super::{environment, follow, print, short, text};
use crate::output::Format;
use crate::{confirm, names, Failure};

const MIN_REASON_CHARS: usize = 8;

pub(super) fn env_arg() -> Arg {
    Arg::new("env")
        .long("env")
        .value_name("NAME")
        .help("orgs/{org}/projects/{project}/envs/{env}; default: the linked or key's environment")
}

pub(super) fn follow_args(cmd: Command) -> Command {
    cmd.arg(
        Arg::new("timeout")
            .long("timeout")
            .value_name("SECONDS")
            .default_value("1800")
            .value_parser(clap::value_parser!(u64).range(1..))
            .help("Stop following the Release after this long (exit 1)"),
    )
}

pub(crate) fn command() -> Command {
    follow_args(
        Command::new("force-promote")
            .about("Record an audited break-glass operator admission for a commit SHA or Release (requires release:admin)")
            .arg(
                Arg::new("target")
                    .required(true)
                    .value_name("COMMIT_OR_RELEASE")
                    .help("Full 40-character commit SHA or Release id (rel_… or full resource name)"),
            )
            .arg(
                Arg::new("reason")
                    .long("reason")
                    .required(true)
                    .value_name("REASON")
                    .help("Audited justification recorded in operator admissions and audit log (min 8 chars)"),
            )
            .arg(env_arg())
            .arg(
                Arg::new("ttl")
                    .long("ttl")
                    .value_name("DURATION")
                    .help("Admission validity window, e.g. 3600s or 86400s (default: 86400s, max: 604800s)"),
            ),
    )
}

fn is_commit_sha(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn build_request_body(
    env: &str,
    target: &str,
    resolved_release: Option<String>,
    reason: &str,
    ttl: Option<&str>,
) -> Result<Value, Failure> {
    let reason = reason.trim();
    if reason.chars().count() < MIN_REASON_CHARS {
        return Err(Failure::Usage(
            "--reason: provide at least 8 characters describing why this commit is force-promoted"
                .into(),
        ));
    }
    let mut body = json!({
        "parent": env,
        "reason": reason,
    });
    if let Some(release) = resolved_release {
        body["release"] = json!(release);
    } else if is_commit_sha(target.trim()) {
        body["commit"] = json!(target.trim().to_ascii_lowercase());
    } else {
        body["release"] = json!(format!("{env}/releases/{}", target.trim()));
    }
    if let Some(ttl) = ttl.map(str::trim).filter(|s| !s.is_empty()) {
        body["ttl"] = json!(ttl);
    }
    Ok(body)
}

pub(crate) async fn run(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
    format: Format,
    yes: bool,
    no_wait: bool,
) -> Result<(), Failure> {
    let env = environment(client, sub, org).await?;
    let target = sub
        .get_one::<String>("target")
        .expect("required")
        .trim()
        .to_owned();
    let reason = sub
        .get_one::<String>("reason")
        .expect("required")
        .trim()
        .to_owned();
    let ttl = sub.get_one::<String>("ttl").map(String::as_str);

    let resolved_release = if target.starts_with("orgs/") {
        Some(names::resolve(client, &target).await?)
    } else {
        None
    };
    let body = build_request_body(&env, &target, resolved_release, &reason, ttl)?;
    if !yes {
        confirm(&format!(
            "Force-promote {} in {} (reason: {reason})?",
            short(&target),
            short(&env),
        ))?;
    }
    let op = client
        .invoke("release.releases.force_promote", body)
        .await?;
    let release_name = text(&op, "/response/name");
    if no_wait || release_name.is_empty() {
        let payload = op.get("response").unwrap_or(&op);
        if format == Format::Table && release_name.is_empty() {
            println!(
                "admitted {} in {} (pending controller mint/rollout)",
                text(payload, "/source_sha"),
                short(&env)
            );
        } else {
            print(payload, format);
        }
        return Ok(());
    }
    let timeout = Duration::from_secs(*sub.get_one::<u64>("timeout").expect("defaulted"));
    follow(client, release_name, timeout, format).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_promote_parses_commit_and_release_arguments() {
        let sha = "a".repeat(40);
        let m = command()
            .try_get_matches_from([
                "force-promote",
                &sha,
                "--reason",
                "incident-99: verify down",
                "--env",
                "orgs/o/projects/p/envs/e",
                "--ttl",
                "3600s",
            ])
            .unwrap();
        assert_eq!(m.get_one::<String>("target").unwrap(), &sha);
        assert_eq!(
            m.get_one::<String>("reason").unwrap(),
            "incident-99: verify down"
        );
        assert_eq!(m.get_one::<String>("ttl").unwrap(), "3600s");
        assert!(command()
            .try_get_matches_from(["force-promote", &sha])
            .is_err());
    }

    #[test]
    fn build_request_body_routes_sha_vs_release_and_enforces_reason_length() {
        let env = "orgs/o/projects/p/envs/e";
        let sha = "A".repeat(40);
        let commit_req =
            build_request_body(env, &sha, None, "incident-100: verify down", Some("3600s"))
                .unwrap();
        assert_eq!(
            commit_req,
            json!({
                "parent": env,
                "commit": "a".repeat(40),
                "reason": "incident-100: verify down",
                "ttl": "3600s",
            })
        );

        let rel_req =
            build_request_body(env, "rel_01abc", None, "incident-101: stuck check", None).unwrap();
        assert_eq!(
            rel_req,
            json!({
                "parent": env,
                "release": "orgs/o/projects/p/envs/e/releases/rel_01abc",
                "reason": "incident-101: stuck check",
            })
        );

        let full_req = build_request_body(
            env,
            "orgs/o/projects/p/envs/e/releases/rel_01xyz",
            Some("orgs/o/projects/p/envs/e/releases/rel_01xyz".into()),
            "incident-102: full name",
            None,
        )
        .unwrap();
        assert_eq!(
            full_req["release"],
            "orgs/o/projects/p/envs/e/releases/rel_01xyz"
        );

        assert!(build_request_body(env, &sha, None, "too sh", None).is_err());
    }
}
