//! `sylphx logs`: stream runtime service logs (`observability.log_entries.query`)
//! or build/deployment attempt logs (`sylphx build logs`).

use std::collections::VecDeque;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};
use sylphx::Client;

use crate::output::{self, Format};
use crate::{build_run, names, Defaults, Failure};

const ENV_PATTERN: &str = "orgs/{org}/projects/{project}/envs/{env}";
const POLL_INTERVAL: Duration = Duration::from_secs(2);
const EXIT_INTERRUPTED: u8 = 130;

/// Build the `sylphx logs` command.
pub fn command() -> Command {
    Command::new("logs")
        .about("Tail service runtime logs or build logs for the linked environment")
        .arg(
            Arg::new("target")
                .value_name("BUILD_OR_ATTEMPT")
                .index(1)
                .help("Optional build (`b…`) or Hosting build-attempt (`bda_…`) id; omit for service runtime logs"),
        )
        .arg(
            Arg::new("env")
                .long("env")
                .value_name("NAME")
                .help("orgs/{org}/projects/{project}/envs/{env}; default: linked environment"),
        )
        .arg(
            Arg::new("service")
                .long("service")
                .short('s')
                .value_name("NAME")
                .help("Filter runtime logs to a service name (e.g. web, api)"),
        )
        .arg(
            Arg::new("level")
                .long("level")
                .value_name("SEVERITY")
                .value_parser(["trace", "debug", "info", "warn", "error", "fatal"])
                .ignore_case(true)
                .help("Filter runtime logs by severity"),
        )
        .arg(
            Arg::new("search")
                .long("search")
                .value_name("TEXT")
                .help("Filter runtime logs whose body contains TEXT"),
        )
        .arg(
            Arg::new("since")
                .long("since")
                .value_name("DURATION")
                .default_value("1h")
                .help("Lookback window (e.g. 15m, 1h, 24h, 7d)"),
        )
        .arg(
            Arg::new("limit")
                .long("limit")
                .short('n')
                .value_name("N")
                .default_value("100")
                .value_parser(clap::value_parser!(u32).range(1..=1000))
                .help("Maximum log entries per fetch (1..=1000)"),
        )
        .arg(
            Arg::new("follow")
                .long("follow")
                .action(ArgAction::SetTrue)
                .help("Follow live log entries until interrupted"),
        )
        .arg(
            Arg::new("cursor")
                .long("cursor")
                .value_name("TOKEN")
                .help("Resume a Hosting build-attempt log after this cursor"),
        )
        .arg(
            Arg::new("show-cursor")
                .long("show-cursor")
                .action(ArgAction::SetTrue)
                .help("Print the Hosting build-attempt log cursor to stderr"),
        )
}

fn is_build_target(target: &str) -> bool {
    target.starts_with("bda_")
        || target.starts_with("bld_")
        || target.contains("/builds/")
        || target.contains("/build_attempts/")
        || (target.starts_with('b')
            && target.len() >= 4
            && target.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn parse_since(raw: &str) -> Result<Duration, Failure> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(Failure::Usage("--since cannot be empty".into()));
    }
    let (digits, mult) = if let Some(v) = raw.strip_suffix('s') {
        (v, 1u64)
    } else if let Some(v) = raw.strip_suffix('m') {
        (v, 60)
    } else if let Some(v) = raw.strip_suffix('h') {
        (v, 3600)
    } else if let Some(v) = raw.strip_suffix('d') {
        (v, 86_400)
    } else {
        return Err(Failure::Usage(format!(
            "invalid --since `{raw}`: expected <N>s, <N>m, <N>h, or <N>d (e.g. 15m, 1h)"
        )));
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| Failure::Usage(format!("invalid --since duration `{raw}`")))?;
    if n == 0 {
        return Err(Failure::Usage("--since must be greater than zero".into()));
    }
    Ok(Duration::from_secs(n.saturating_mul(mult)))
}

fn unix_secs_to_rfc3339(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil-from-days algorithm in UTC.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn escape_filter_str(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn build_filter(
    service: Option<&str>,
    level: Option<&str>,
    search: Option<&str>,
) -> Option<String> {
    let mut terms = Vec::new();
    if let Some(svc) = service.map(str::trim).filter(|s| !s.is_empty()) {
        terms.push(format!("service_name = \"{}\"", escape_filter_str(svc)));
    }
    if let Some(lvl) = level.map(str::trim).filter(|s| !s.is_empty()) {
        let upper = lvl.to_ascii_uppercase();
        terms.push(format!("severity = \"LOG_SEVERITY_{upper}\""));
    }
    if let Some(needle) = search.map(str::trim).filter(|s| !s.is_empty()) {
        terms.push(format!("body : \"{}\"", escape_filter_str(needle)));
    }
    (!terms.is_empty()).then(|| terms.join(" AND "))
}

fn short_severity(raw: &str) -> &str {
    raw.strip_prefix("LOG_SEVERITY_")
        .or_else(|| raw.strip_prefix("SEVERITY_"))
        .unwrap_or(raw)
}

fn format_entry(entry: &Value) -> String {
    let time = entry
        .get("log_time")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let level = short_severity(
        entry
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("INFO"),
    );
    let service = entry
        .get("service_name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("-");
    let body = entry
        .get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end();
    format!("{time}  {level:<5}  [{service}]  {body}")
}

async fn resolve_env(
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
    let mut defaults = Defaults {
        client,
        link: None,
        org: org.map(str::to_owned),
    };
    defaults.at(ENV_PATTERN).await
}

fn entry_id(entry: &Value) -> String {
    entry
        .get("uid")
        .or_else(|| entry.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{}:{}",
                entry.get("log_time").and_then(Value::as_str).unwrap_or(""),
                entry.get("body").and_then(Value::as_str).unwrap_or("")
            )
        })
}

fn print_entries(entries: &[Value], format: Format) {
    match format {
        Format::Json => {
            for entry in entries {
                println!("{}", serde_json::to_string(entry).unwrap_or_default());
            }
        }
        Format::Yaml | Format::Name => {
            println!(
                "{}",
                output::render(&json!({ "log_entries": entries }), format)
            );
        }
        Format::Table => {
            for entry in entries {
                println!("{}", format_entry(entry));
            }
        }
    }
}

/// Dispatch `sylphx logs`.
pub async fn run(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
    format: Format,
) -> Result<(), Failure> {
    if let Some(target) = sub.get_one::<String>("target") {
        if !is_build_target(target) {
            return Err(Failure::Usage(format!(
                "unrecognized build target `{target}`: pass a build/attempt id (b…, bda_…), or omit the positional argument and use `--service {target}` for service runtime logs"
            )));
        }
        return build_run::logs_for_target(client, target, sub).await;
    }
    if sub.get_one::<String>("cursor").is_some() || sub.get_flag("show-cursor") {
        return Err(Failure::Usage(
            "--cursor and --show-cursor require a Hosting build-attempt id (bda_…)".into(),
        ));
    }

    let env = resolve_env(client, sub, org).await?;
    let lookback = parse_since(sub.get_one::<String>("since").expect("defaulted"))?;
    let limit = *sub.get_one::<u32>("limit").expect("defaulted");
    let follow = sub.get_flag("follow");
    let filter = build_filter(
        sub.get_one::<String>("service").map(String::as_str),
        sub.get_one::<String>("level").map(String::as_str),
        sub.get_one::<String>("search").map(String::as_str),
    );

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut start_time = unix_secs_to_rfc3339(now_secs.saturating_sub(lookback.as_secs()));

    if !follow {
        let mut req = json!({
            "parent": env,
            "start_time": start_time,
            "order_by": "time desc",
            "page_size": limit,
        });
        if let Some(f) = &filter {
            req["filter"] = Value::String(f.clone());
        }
        let resp = client.invoke("observability.log_entries.query", req).await?;
        let mut entries = resp
            .get("log_entries")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        entries.reverse();
        if entries.is_empty() && matches!(format, Format::Json | Format::Yaml) {
            println!("{}", output::render(&resp, format));
        } else {
            print_entries(&entries, format);
        }
        return Ok(());
    }

    let mut seen_order: VecDeque<String> = VecDeque::new();
    let mut seen_set = std::collections::HashSet::new();
    loop {
        let mut req = json!({
            "parent": env,
            "start_time": start_time,
            "order_by": "time asc",
            "page_size": limit,
        });
        if let Some(f) = &filter {
            req["filter"] = Value::String(f.clone());
        }
        let resp = client.invoke("observability.log_entries.query", req).await?;
        if let Some(entries) = resp.get("log_entries").and_then(Value::as_array) {
            let mut batch = Vec::new();
            for entry in entries {
                let id = entry_id(entry);
                if seen_set.insert(id.clone()) {
                    seen_order.push_back(id);
                    if seen_order.len() > 2048 {
                        if let Some(old) = seen_order.pop_front() {
                            seen_set.remove(&old);
                        }
                    }
                    if let Some(ts) = entry.get("log_time").and_then(Value::as_str) {
                        if !ts.is_empty() {
                            start_time = ts.to_string();
                        }
                    }
                    batch.push(entry.clone());
                }
            }
            if !batch.is_empty() {
                print_entries(&batch, format);
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
            _ = tokio::signal::ctrl_c() => return Err(Failure::Exit(EXIT_INTERRUPTED)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_since_durations_and_rejects_bad_inputs() {
        assert_eq!(parse_since("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_since("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_since("1d").unwrap(), Duration::from_secs(86400));
        assert_eq!(parse_since("30s").unwrap(), Duration::from_secs(30));
        assert!(parse_since("0m").is_err());
        assert!(parse_since("abc").is_err());
        assert!(parse_since("").is_err());
    }

    #[test]
    fn converts_unix_seconds_to_utc_rfc3339() {
        assert_eq!(unix_secs_to_rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(unix_secs_to_rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
    }

    #[test]
    fn builds_valid_aip160_log_filter() {
        assert_eq!(build_filter(None, None, None), None);
        assert_eq!(
            build_filter(Some("web"), Some("error"), Some("timeout \"db\"")).as_deref(),
            Some("service_name = \"web\" AND severity = \"LOG_SEVERITY_ERROR\" AND body : \"timeout \\\"db\\\"\"")
        );
    }

    #[test]
    fn formats_log_entries_and_parses_cli_flags() {
        let formatted = format_entry(&json!({
            "log_time": "2026-12-08T10:00:00Z",
            "severity": "LOG_SEVERITY_WARN",
            "service_name": "api",
            "body": "slow query\n"
        }));
        assert_eq!(
            formatted,
            "2026-12-08T10:00:00Z  WARN   [api]  slow query"
        );

        let cmd = command();
        assert!(cmd.clone().try_get_matches_from(["logs"]).is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["logs", "--service", "web", "--level", "error", "--follow"])
            .is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["logs", "bda_123", "--follow"])
            .is_ok());
    }
}
