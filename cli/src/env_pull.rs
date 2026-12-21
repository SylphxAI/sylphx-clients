//! `sylphx env pull` & short-name environment resolution (`--env production`).
//!
//! Fetches environment secrets concurrently, merges non-secret literal defaults
//! from local `sylphx.toml`, injects canonical `SYLPHX_ENVIRONMENT` / `SYLPHX_ENV`,
//! and optionally mints a short-lived local dev `SYLPHX_SECRET_URL`.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ArgMatches;
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use sylphx::{Client, HttpRequest};

use crate::env_cmd::{
    access_secret_value, format_dotenv_line, list_all_secrets, secret_short_name, write_env_file,
};
use crate::output::Format;
use crate::{names, Defaults, Failure};

const PROJECT_PATTERN: &str = "orgs/{org}/projects/{project}";
const ENV_PATTERN: &str = "orgs/{org}/projects/{project}/envs/{env}";
const PULL_CONCURRENCY: usize = 16;
const DEV_TOKEN_TTL_SECS: u64 = 60 * 60;

/// Resolves `--env` accepting either a full resource path (`orgs/.../envs/...`)
/// or a short slug/id (`production`, `staging`, `development`, `env_...`).
pub(crate) async fn resolve_env_arg(
    client: &Client,
    given: Option<&str>,
    org: Option<&str>,
) -> Result<String, Failure> {
    if let Some(raw) = given {
        let trimmed = raw.trim();
        if trimmed.starts_with("orgs/") {
            return names::resolve(client, trimmed).await;
        }
        let mut defaults = Defaults {
            client,
            link: None,
            org: org.map(str::to_owned),
        };
        let project = defaults.at(PROJECT_PATTERN).await?;
        return names::resolve(client, &format!("{project}/envs/{trimmed}")).await;
    }
    let mut defaults = Defaults {
        client,
        link: None,
        org: org.map(str::to_owned),
    };
    defaults.at(ENV_PATTERN).await
}

/// Runs `sylphx env pull`.
pub(crate) async fn run_pull(
    client: &Client,
    vm: &ArgMatches,
    org: Option<&str>,
    format: Format,
) -> Result<(), Failure> {
    let given_env = vm.get_one::<String>("env").map(String::as_str);
    let env = resolve_env_arg(client, given_env, org).await?;
    let service = vm.get_one::<String>("service").map(String::as_str);
    let with_token = vm.get_flag("with-token");

    let mut entries = pull_env_map_for_env(
        client,
        &env,
        env_override_name(given_env, &env),
        service,
        with_token,
    )
    .await?;
    let lines: Vec<String> = entries
        .iter()
        .map(|(k, v)| format_dotenv_line(k, v))
        .collect();
    let body = if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    };
    let target = vm.get_one::<String>("file").map(String::as_str);
    match target {
        None | Some("-") => {
            if format == Format::Json {
                let map: serde_json::Map<String, Value> =
                    entries.drain_filter_to_json().into_iter().collect();
                println!("{}", serde_json::to_string_pretty(&map).unwrap_or_default());
            } else if !body.is_empty() {
                print!("{body}");
            }
        }
        Some(path) => {
            write_env_file(path, body.as_bytes())?;
            println!("Wrote {} environment variable(s) to {path}.", entries.len());
        }
    }
    Ok(())
}

trait MapToJson {
    fn drain_filter_to_json(&mut self) -> Vec<(String, Value)>;
}

impl MapToJson for BTreeMap<String, String> {
    fn drain_filter_to_json(&mut self) -> Vec<(String, Value)> {
        std::mem::take(self)
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect()
    }
}

/// Infers the manifest `[environments.<name>.env]` lookup key from either
/// the user-supplied `--env` argument or the resolved environment path.
pub(crate) fn env_override_name<'a>(given: Option<&'a str>, resolved: &'a str) -> Option<&'a str> {
    given
        .and_then(|raw| raw.trim().rsplit('/').next())
        .filter(|s| !s.is_empty())
        .or_else(|| resolved.rsplit('/').next().filter(|s| !s.is_empty()))
}

/// Fetches environment secrets concurrently, merges `sylphx.toml` literal `[env]`
/// (plus `[environments.<env_name>.env]` when matched), injects canonical
/// `SYLPHX_ENVIRONMENT` / `SYLPHX_ENV`, and optionally mints a short-lived local
/// dev `SYLPHX_SECRET_URL`.
pub(crate) async fn pull_env_map_for_env(
    client: &Client,
    env: &str,
    env_name: Option<&str>,
    service: Option<&str>,
    with_token: bool,
) -> Result<BTreeMap<String, String>, Failure> {
    let mut map = BTreeMap::new();

    // 1. Seed non-secret literal defaults from local sylphx.toml (lowest priority).
    if let Ok(cwd) = std::env::current_dir() {
        for (k, v) in read_manifest_env_literals_for_env(&cwd, env_name, service) {
            map.insert(k, v);
        }
    }

    // 2. Fetch all environment secrets concurrently (up to 16 in-flight).
    let secrets = list_all_secrets(client, env).await?;
    let to_fetch: Vec<(String, String)> = secrets
        .iter()
        .filter_map(|item| {
            let name = item.get("name").and_then(Value::as_str)?;
            let latest = item
                .pointer("/status/latest_version")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some((secret_short_name(name).to_string(), latest.to_string()))
        })
        .collect();

    let fetched: Vec<Result<(String, String), Failure>> = stream::iter(to_fetch)
        .map(|(key, version)| async move {
            let val = access_secret_value(client, &version).await?;
            Ok((key, val))
        })
        .buffer_unordered(PULL_CONCURRENCY)
        .collect()
        .await;

    for pair in fetched {
        let (k, v) = pair?;
        map.insert(k, v);
    }

    // 3. Inject canonical runtime coordinates so `@sylphx/sdk` / `sylphx-rs` auto-infer `parent`.
    map.entry("SYLPHX_ENVIRONMENT".into())
        .or_insert_with(|| env.to_string());
    if let Some(env_id) = env.rsplit('/').next().filter(|s| !s.is_empty()) {
        map.entry("SYLPHX_ENV".into())
            .or_insert_with(|| env_id.to_string());
    }

    // 4. Optionally mint a short-lived 1h local dev token and emit SYLPHX_SECRET_URL.
    if with_token {
        if let Some(secret_url) = mint_local_dev_secret_url(client, env).await? {
            map.insert("SYLPHX_SECRET_URL".into(), secret_url);
        }
    }

    Ok(map)
}

async fn mint_local_dev_secret_url(client: &Client, env: &str) -> Result<Option<String>, Failure> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let expires_at = format_rfc3339_utc(now_secs + DEV_TOKEN_TTL_SECS);
    let resp: Value = client
        .call(HttpRequest {
            method: "POST",
            path: format!("/v1/{env}/api_keys"),
            query: vec![],
            body: Some(json!({
                "spec": {
                    "scopes": ["*:read", "*:write"],
                    "label": "local-dev-env-pull",
                    "expire_time": expires_at,
                }
            })),
            mutation: true,
            origin: None,
            effect_ids: false,
        })
        .await?;
    let Some(secret) = resp
        .pointer("/status/secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let host = client
        .transport()
        .base_url()
        .strip_prefix("https://")
        .or_else(|| client.transport().base_url().strip_prefix("http://"))
        .unwrap_or("api.sylphx.com");
    Ok(Some(format!("sylphx://{secret}@{host}")))
}

fn format_rfc3339_utc(secs: u64) -> String {
    let z = (secs / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let r = secs % 86400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        r / 3600,
        r % 3600 / 60,
        r % 60
    )
}

/// Reads non-secret literal `[env]` (and `[services.<service>.env]`) defaults from `sylphx.toml`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_manifest_env_literals(
    dir: &Path,
    service: Option<&str>,
) -> BTreeMap<String, String> {
    read_manifest_env_literals_for_env(dir, None, service)
}

/// Reads non-secret literal `[env]` defaults from `sylphx.toml`, overlaying
/// `[environments.<env_name>.env]` and `[services.<service>.env]` when present.
pub(crate) fn read_manifest_env_literals_for_env(
    dir: &Path,
    env_name: Option<&str>,
    service: Option<&str>,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let path = dir.join("sylphx.toml");
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return out;
    };
    let Ok(doc) = raw.parse::<toml::Value>() else {
        return out;
    };
    collect_env_table(doc.get("env"), &mut out);
    if let Some(env_key) = env_name {
        if let Some(env_node) = doc
            .get("environments")
            .and_then(toml::Value::as_table)
            .and_then(|envs| envs.get(env_key))
        {
            collect_env_table(env_node.get("env"), &mut out);
        }
    }
    if let Some(svc_name) = service {
        if let Some(services) = doc.get("services") {
            if let Some(tbl) = services.as_table() {
                if let Some(svc) = tbl.get(svc_name) {
                    collect_env_table(svc.get("env"), &mut out);
                }
            } else if let Some(arr) = services.as_array() {
                for svc in arr {
                    if svc.get("name").and_then(toml::Value::as_str) == Some(svc_name) {
                        collect_env_table(svc.get("env"), &mut out);
                    }
                }
            }
        }
    }
    out
}

/// Extracts a non-secret literal value from a single `[env]` TOML entry.
///
/// Supports canonical ADR-2938 object form (`KEY = { value = "..." }` and
/// `[env.KEY]\nvalue = "..."`) as well as legacy bare scalars (`String`,
/// `Integer`, `Boolean`). Fails closed (`None`) for secret or resource
/// bindings (`from_secret`, `from_resource`, `from`) and `secret = true`.
fn extract_env_literal(value: &toml::Value) -> Option<String> {
    match value {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(n) => Some(n.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        toml::Value::Table(entry) => {
            if entry
                .get("secret")
                .is_some_and(|v| v.as_bool() != Some(false))
                || entry.contains_key("from_secret")
                || entry.contains_key("from_resource")
                || entry.contains_key("from")
            {
                return None;
            }
            match entry.get("value")? {
                toml::Value::String(s) => Some(s.clone()),
                toml::Value::Integer(n) => Some(n.to_string()),
                toml::Value::Boolean(b) => Some(b.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Collects non-secret literal `[env]` entries from a TOML table node into `out`.
pub(crate) fn collect_env_table(node: Option<&toml::Value>, out: &mut BTreeMap<String, String>) {
    let Some(tbl) = node.and_then(toml::Value::as_table) else {
        return;
    };
    for (k, v) in tbl {
        if let Some(literal) = extract_env_literal(v) {
            out.insert(k.clone(), literal);
        }
    }
}

/// Extracts non-secret literal `[env]` entries from a TOML table node into a new map.
pub(crate) fn extract_env_map(node: Option<&toml::Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    collect_env_table(node, &mut out);
    out
}

#[cfg(test)]
#[path = "env_pull_tests.rs"]
mod tests;
