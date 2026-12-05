//! Org & Workspace Model Aliases (`sylphx ai aliases ...`).
//!
//! Calls `/v1/ai/model-aliases*` with the caller's `sylphx login` Device Flow
//! key or `SYLPHX_API_KEY` (`ai:aliases.read` / `ai:aliases.write`), supporting
//! weighted canary splits (`--target model=weight_bps`) and atomic revision
//! rollback (`sylphx ai aliases rollback <slug> --revision <n>`).

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};
use sylphx::{Client, HttpRequest};

use crate::context::{self, Resolved};
use crate::output::{self, Format};
use crate::{confirm, Failure};

pub(crate) const COMMAND: &str = "aliases";

pub(crate) fn command() -> Command {
    let project_arg = || {
        Arg::new("project")
            .long("project")
            .value_name("PROJECT_ID")
            .help("Project ID (`prj_...`) for project-scoped override; omit for org-level default")
    };
    let slug_arg = || {
        Arg::new("slug")
            .value_name("SLUG")
            .required(true)
            .help("Alias slug (e.g. `prod-fast` or `alias/prod-fast`)")
    };
    let reason_arg = || {
        Arg::new("reason")
            .long("reason")
            .value_name("TEXT")
            .default_value("")
            .help("Audit reason recorded on the immutable revision trail")
    };

    Command::new(COMMAND)
        .about("Manage org and project model aliases (alias/<slug>), canary weights, and rollbacks")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("list")
                .about("List org defaults and project overrides")
                .arg(project_arg())
                .arg(
                    Arg::new("project-only")
                        .long("project-only")
                        .action(ArgAction::SetTrue)
                        .help("Exclude org-level defaults when --project is set"),
                ),
        )
        .subcommand(
            Command::new("get")
                .about("Show one model alias")
                .arg(slug_arg())
                .arg(project_arg())
                .arg(
                    Arg::new("resolve")
                        .long("resolve")
                        .action(ArgAction::SetTrue)
                        .help("Resolve effective alias for --project (project override -> org default)"),
                ),
        )
        .subcommand(
            Command::new("set")
                .about("Create or update a model alias with 1-4 weighted catalog targets (SUM = 10000 bps)")
                .arg(slug_arg())
                .arg(project_arg())
                .arg(
                    Arg::new("target")
                        .long("target")
                        .short('t')
                        .value_name("MODEL[=BPS]")
                        .required(true)
                        .action(ArgAction::Append)
                        .help("Target model SKU and optional weight in basis points (default 10000 for a single target), e.g. --target openai/gpt-6.1-terra=9000 --target google/gemini-4-carbon-high=1000"),
                )
                .arg(
                    Arg::new("description")
                        .long("description")
                        .value_name("TEXT")
                        .default_value("")
                        .help("Human-readable description of this alias"),
                )
                .arg(reason_arg()),
        )
        .subcommand(
            Command::new("revisions")
                .about("List immutable audit revisions for a model alias")
                .arg(slug_arg())
                .arg(project_arg())
                .arg(
                    Arg::new("limit")
                        .long("limit")
                        .value_name("N")
                        .value_parser(clap::value_parser!(u32).range(1..=100))
                        .default_value("20")
                        .help("Maximum revisions to return (1-100)"),
                ),
        )
        .subcommand(
            Command::new("rollback")
                .about("Atomically roll back a model alias to a prior immutable revision")
                .arg(slug_arg())
                .arg(
                    Arg::new("revision")
                        .long("revision")
                        .short('r')
                        .value_name("N")
                        .required(true)
                        .value_parser(clap::value_parser!(i64).range(1..))
                        .help("Prior revision number to restore"),
                )
                .arg(project_arg())
                .arg(reason_arg()),
        )
        .subcommand(
            Command::new("delete")
                .about("Delete a model alias (appends an immutable deletion revision)")
                .arg(slug_arg())
                .arg(project_arg())
                .arg(reason_arg()),
        )
}

fn normalize_slug(raw: &str) -> Result<String, Failure> {
    let trimmed = raw.trim();
    let slug = trimmed.strip_prefix("alias/").unwrap_or(trimmed);
    let bytes = slug.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes.iter().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    if !valid {
        return Err(Failure::Usage(
            "alias slug must match ^[a-z0-9][a-z0-9._-]{0,62}$ (optionally prefixed with alias/)"
                .into(),
        ));
    }
    Ok(slug.to_string())
}

fn parse_targets(raw_targets: &[String]) -> Result<Vec<Value>, Failure> {
    if raw_targets.is_empty() || raw_targets.len() > 4 {
        return Err(Failure::Usage(
            "provide between 1 and 4 --target entries".into(),
        ));
    }
    let mut parsed = Vec::with_capacity(raw_targets.len());
    let mut sum: u32 = 0;
    for raw in raw_targets {
        let (model_id, weight_bps) = match raw.rsplit_once('=') {
            Some((model, bps_str)) => {
                let bps: u32 = bps_str.trim().parse().map_err(|_| {
                    Failure::Usage(format!(
                        "invalid weight_bps in `{raw}`: expected integer 1..=10000"
                    ))
                })?;
                (model.trim(), bps)
            }
            None if raw_targets.len() == 1 => (raw.trim(), 10_000),
            None => {
                return Err(Failure::Usage(format!(
                    "target `{raw}` requires an explicit =WEIGHT_BPS when multiple targets are specified"
                )));
            }
        };
        if model_id.is_empty() || !model_id.contains('/') || model_id.starts_with("alias/") {
            return Err(Failure::Usage(format!(
                "invalid target model `{model_id}`: expected canonical catalog SKU (`provider/model`)"
            )));
        }
        if weight_bps == 0 || weight_bps > 10_000 {
            return Err(Failure::Usage(format!(
                "target `{model_id}` weight_bps must be between 1 and 10000"
            )));
        }
        sum = sum.saturating_add(weight_bps);
        parsed.push(json!({ "model_id": model_id, "weight_bps": weight_bps }));
    }
    if sum != 10_000 {
        return Err(Failure::Usage(format!(
            "target weights must sum to 10000 basis points (100.00%), got {sum}"
        )));
    }
    Ok(parsed)
}

pub(crate) async fn run(
    credentials: Option<Resolved>,
    matches: &ArgMatches,
    format: Format,
) -> Result<(), Failure> {
    let (verb, sub) = matches.subcommand().expect("subcommand required");
    let credentials = credentials.ok_or_else(|| {
        Failure::Usage("not signed in: run `sylphx login` or set SYLPHX_API_KEY".into())
    })?;
    let client = Client::new(
        context::client_builder(&credentials)
            .max_retries(0)
            .build()?,
    );

    let project_id = sub.get_one::<String>("project").map(String::as_str);

    let response: Value = match verb {
        "list" => {
            let mut query = Vec::new();
            if let Some(prj) = project_id {
                query.push(("project_id".to_string(), prj.to_string()));
            }
            if sub.get_flag("project-only") {
                query.push(("include_org_defaults".to_string(), "false".to_string()));
            }
            client
                .call(HttpRequest {
                    method: "GET",
                    path: "/v1/ai/model-aliases".into(),
                    query,
                    mutation: false,
                    body: None,
                    origin: None,
                    effect_ids: false,
                })
                .await?
        }
        "get" => {
            let slug = normalize_slug(sub.get_one::<String>("slug").expect("slug"))?;
            let mut query = Vec::new();
            if let Some(prj) = project_id {
                query.push(("project_id".to_string(), prj.to_string()));
            }
            if sub.get_flag("resolve") {
                query.push(("resolve".to_string(), "true".to_string()));
            }
            client
                .call(HttpRequest {
                    method: "GET",
                    path: format!("/v1/ai/model-aliases/{slug}"),
                    query,
                    mutation: false,
                    body: None,
                    origin: None,
                    effect_ids: false,
                })
                .await?
        }
        "set" => {
            let slug = normalize_slug(sub.get_one::<String>("slug").expect("slug"))?;
            let raw_targets: Vec<String> = sub
                .get_many::<String>("target")
                .expect("targets")
                .cloned()
                .collect();
            let targets = parse_targets(&raw_targets)?;
            let description = sub
                .get_one::<String>("description")
                .map(String::as_str)
                .unwrap_or("");
            let reason = sub
                .get_one::<String>("reason")
                .map(String::as_str)
                .unwrap_or("");
            client
                .call(HttpRequest {
                    method: "PUT",
                    path: format!("/v1/ai/model-aliases/{slug}"),
                    query: vec![],
                    mutation: true,
                    body: Some(json!({
                        "project_id": project_id,
                        "description": description,
                        "targets": targets,
                        "reason": reason,
                    })),
                    origin: None,
                    effect_ids: false,
                })
                .await?
        }
        "revisions" => {
            let slug = normalize_slug(sub.get_one::<String>("slug").expect("slug"))?;
            let limit = sub.get_one::<u32>("limit").copied().unwrap_or(20);
            let mut query = vec![("limit".to_string(), limit.to_string())];
            if let Some(prj) = project_id {
                query.push(("project_id".to_string(), prj.to_string()));
            }
            client
                .call(HttpRequest {
                    method: "GET",
                    path: format!("/v1/ai/model-aliases/{slug}/revisions"),
                    query,
                    mutation: false,
                    body: None,
                    origin: None,
                    effect_ids: false,
                })
                .await?
        }
        "rollback" => {
            let slug = normalize_slug(sub.get_one::<String>("slug").expect("slug"))?;
            let revision = *sub.get_one::<i64>("revision").expect("revision");
            let reason = sub
                .get_one::<String>("reason")
                .map(String::as_str)
                .unwrap_or("");
            client
                .call(HttpRequest {
                    method: "POST",
                    path: format!("/v1/ai/model-aliases/{slug}/rollback"),
                    query: vec![],
                    mutation: true,
                    body: Some(json!({
                        "revision": revision,
                        "project_id": project_id,
                        "reason": reason,
                    })),
                    origin: None,
                    effect_ids: false,
                })
                .await?
        }
        "delete" => {
            let slug = normalize_slug(sub.get_one::<String>("slug").expect("slug"))?;
            if !sub.get_flag("yes") {
                let scope_desc = project_id
                    .map(|p| format!("project {p}"))
                    .unwrap_or_else(|| "org default".into());
                confirm(&format!(
                    "Delete model alias `alias/{slug}` ({scope_desc})?"
                ))?;
            }
            let reason = sub
                .get_one::<String>("reason")
                .map(String::as_str)
                .unwrap_or("");
            let mut query = Vec::new();
            if let Some(prj) = project_id {
                query.push(("project_id".to_string(), prj.to_string()));
            }
            client
                .call(HttpRequest {
                    method: "DELETE",
                    path: format!("/v1/ai/model-aliases/{slug}"),
                    query,
                    mutation: true,
                    body: (!reason.is_empty()).then(|| json!({ "reason": reason })),
                    origin: None,
                    effect_ids: false,
                })
                .await?
        }
        other => {
            return Err(Failure::Usage(format!(
                "unknown ai aliases command: {other}"
            )))
        }
    };

    println!("{}", output::render(&response, format));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_normalization_strips_optional_prefix_and_enforces_grammar() {
        assert_eq!(normalize_slug("prod-fast").unwrap(), "prod-fast");
        assert_eq!(
            normalize_slug("alias/prod.fast_v2").unwrap(),
            "prod.fast_v2"
        );
        assert!(normalize_slug("BadCaps").is_err());
        assert!(normalize_slug("alias/a/b").is_err());
        assert!(normalize_slug("-leading-dash").is_err());
    }

    #[test]
    fn target_parser_handles_single_default_and_weighted_splits() {
        let single = parse_targets(&["openai/gpt-6.1-terra".into()]).unwrap();
        assert_eq!(
            single,
            vec![json!({"model_id": "openai/gpt-6.1-terra", "weight_bps": 10000})]
        );

        let split = parse_targets(&[
            "openai/gpt-6.1-terra=9000".into(),
            "google/gemini-4-carbon-high=1000".into(),
        ])
        .unwrap();
        assert_eq!(split.len(), 2);

        assert!(parse_targets(&["openai/gpt-6.1-terra=9000".into()]).is_err());
        assert!(parse_targets(&["alias/other=10000".into()]).is_err());
        assert!(parse_targets(&[
            "openai/gpt-6.1-terra".into(),
            "google/gemini-4-carbon-high".into(),
        ])
        .is_err());
    }
}
