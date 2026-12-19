//! `sylphx dev`: local multi-service development runner with `sylphx.toml`
//! discovery, `.env.local` loading, optional `--pull` refresh, canonical
//! Layer 1 runtime identity injection, and sibling `<PEER>_INTERNAL_URL` wiring.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use clap::{Arg, ArgAction, ArgMatches, Command};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command as TokioCommand;

use crate::env_cmd::{format_dotenv_line, write_env_file};
use crate::env_pull;
use crate::Failure;

/// Build the `sylphx dev` command.
pub fn command() -> Command {
    Command::new("dev")
        .about("Run services from sylphx.toml locally with env injection and sibling service wiring")
        .arg(
            Arg::new("service")
                .long("service")
                .short('s')
                .value_name("NAME")
                .action(ArgAction::Append)
                .help("Run only the named service(s) from sylphx.toml"),
        )
        .arg(
            Arg::new("port")
                .long("port")
                .short('p')
                .value_name("PORT")
                .default_value("3000")
                .value_parser(clap::value_parser!(u16))
                .help("Starting port for services without an explicit port in sylphx.toml"),
        )
        .arg(
            Arg::new("env-file")
                .long("env-file")
                .value_name("PATH")
                .default_value(".env.local")
                .help("Local env file loaded before starting services (falls back to .env)"),
        )
        .arg(
            Arg::new("pull")
                .long("pull")
                .action(ArgAction::SetTrue)
                .help("Pull environment secrets into --env-file before starting"),
        )
        .arg(
            Arg::new("env")
                .long("env")
                .value_name("NAME")
                .help("Environment slug or full path to pull when --pull is set"),
        )
        .arg(
            Arg::new("with-token")
                .long("with-token")
                .action(ArgAction::SetTrue)
                .help("With --pull, mint a short-lived local dev SYLPHX_SECRET_URL"),
        )
        .arg(
            Arg::new("dry-run")
                .long("dry-run")
                .action(ArgAction::SetTrue)
                .help("Print the resolved local service plan without spawning processes"),
        )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalServicePlan {
    pub name: String,
    pub dir: PathBuf,
    pub command: String,
    pub port: u16,
    pub env: BTreeMap<String, String>,
}

/// Dispatch `sylphx dev`.
pub async fn run(
    client_fn: impl std::future::Future<Output = Result<sylphx::Client, Failure>>,
    sub: &ArgMatches,
    org: Option<&str>,
) -> Result<(), Failure> {
    let cwd = std::env::current_dir().map_err(|e| Failure::Usage(e.to_string()))?;
    let env_file = sub
        .get_one::<String>("env-file")
        .map(String::as_str)
        .unwrap_or(".env.local");

    if sub.get_flag("pull") {
        let client = client_fn.await?;
        let env_path = env_pull::resolve_env_arg(
            &client,
            sub.get_one::<String>("env").map(String::as_str),
            org,
        )
        .await?;
        let pulled =
            env_pull::pull_env_map(&client, &env_path, None, sub.get_flag("with-token")).await?;
        let lines: Vec<String> = pulled
            .iter()
            .map(|(k, v)| format_dotenv_line(k, v))
            .collect();
        let body = if lines.is_empty() {
            String::new()
        } else {
            format!("{}\n", lines.join("\n"))
        };
        write_env_file(env_file, body.as_bytes())?;
        eprintln!(
            "sylphx dev: refreshed {env_file} ({} variables).",
            pulled.len()
        );
    } else {
        drop(client_fn);
    }

    let base_port = *sub.get_one::<u16>("port").unwrap_or(&3000);
    let selected: Vec<String> = sub
        .get_many::<String>("service")
        .map(|vals| vals.cloned().collect())
        .unwrap_or_default();

    let plans = build_local_plan(&cwd, base_port, env_file, &selected)?;
    if plans.is_empty() {
        return Err(Failure::Usage(
            "no services found to run; create a sylphx.toml or run inside a project directory"
                .into(),
        ));
    }

    for plan in &plans {
        eprintln!(
            "sylphx dev: [{}] http://127.0.0.1:{} -> `{}` (cwd: {})",
            plan.name,
            plan.port,
            plan.command,
            plan.dir.display()
        );
    }
    if sub.get_flag("dry-run") {
        return Ok(());
    }

    let mut children = Vec::with_capacity(plans.len());
    for plan in plans {
        let mut cmd = shell_command(&plan.command);
        cmd.current_dir(&plan.dir)
            .envs(&plan.env)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            Failure::Refused(format!(
                "failed to start service `{}` (`{}`): {e}",
                plan.name, plan.command
            ))
        })?;
        if let Some(stdout) = child.stdout.take() {
            let tag = plan.name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    println!("[{tag}] {line}");
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let tag = plan.name.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    eprintln!("[{tag}] {line}");
                }
            });
        }
        children.push((plan.name, child));
    }

    tokio::signal::ctrl_c()
        .await
        .map_err(|e| Failure::Refused(format!("signal wait failed: {e}")))?;
    eprintln!("\nsylphx dev: shutting down {} service(s)...", children.len());
    for (name, mut child) in children {
        let _ = child.start_kill();
        let _ = child.wait().await;
        eprintln!("sylphx dev: stopped [{name}].");
    }
    Ok(())
}

fn shell_command(command: &str) -> TokioCommand {
    #[cfg(windows)]
    {
        let mut c = TokioCommand::new("cmd");
        c.args(["/C", command]);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = TokioCommand::new("sh");
        c.args(["-c", command]);
        c
    }
}

pub(crate) fn build_local_plan(
    cwd: &Path,
    base_port: u16,
    env_file: &str,
    selected: &[String],
) -> Result<Vec<LocalServicePlan>, Failure> {
    let mut base_env = BTreeMap::new();
    for candidate in [".env", env_file] {
        let path = cwd.join(candidate);
        if let Ok(raw) = std::fs::read_to_string(&path) {
            for (k, v) in parse_dotenv(&raw) {
                base_env.insert(k, v);
            }
        }
    }

    let manifest_path = cwd.join("sylphx.toml");
    let raw_services = if manifest_path.exists() {
        let raw = std::fs::read_to_string(&manifest_path)
            .map_err(|e| Failure::Usage(format!("reading {}: {e}", manifest_path.display())))?;
        let doc: toml::Value = raw
            .parse()
            .map_err(|e| Failure::Usage(format!("parsing {}: {e}", manifest_path.display())))?;
        for (k, v) in extract_env_map(doc.get("env")) {
            base_env.entry(k).or_insert(v);
        }
        parse_manifest_services(&doc, cwd, base_port)
    } else {
        let detected = detect_default_command(cwd).ok_or_else(|| {
            Failure::Usage(
                "no sylphx.toml found and could not infer a local dev command (expected package.json or Cargo.toml)".into(),
            )
        })?;
        vec![RawService {
            name: "app".into(),
            dir: cwd.to_path_buf(),
            command: detected,
            port: base_port,
            env: BTreeMap::new(),
        }]
    };

    let sibling_ports: BTreeMap<String, u16> = raw_services
        .iter()
        .map(|s| (s.name.clone(), s.port))
        .collect();

    let mut plans = Vec::new();
    for svc in raw_services {
        if !selected.is_empty() && !selected.iter().any(|s| s == &svc.name) {
            continue;
        }
        let mut env = base_env.clone();
        for (k, v) in svc.env {
            env.insert(k, v);
        }
        let origin = format!("http://127.0.0.1:{}", svc.port);
        env.insert("PORT".into(), svc.port.to_string());
        env.insert("SYLPHX_ENV".into(), "development".into());
        env.insert("SYLPHX_SERVICE".into(), svc.name.clone());
        env.entry("SYLPHX_PUBLIC_URL".into())
            .or_insert_with(|| origin.clone());
        env.entry("SYLPHX_PRODUCTION_URL".into())
            .or_insert_with(|| origin);
        for (peer, peer_port) in &sibling_ports {
            if peer == &svc.name {
                continue;
            }
            let prefix = peer
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
                .collect::<String>();
            let url = format!("http://127.0.0.1:{peer_port}");
            env.entry(format!("{prefix}_INTERNAL_URL"))
                .or_insert_with(|| url.clone());
            env.entry(format!("{prefix}_URL")).or_insert(url);
        }
        plans.push(LocalServicePlan {
            name: svc.name,
            dir: svc.dir,
            command: svc.command,
            port: svc.port,
            env,
        });
    }
    Ok(plans)
}

struct RawService {
    name: String,
    dir: PathBuf,
    command: String,
    port: u16,
    env: BTreeMap<String, String>,
}

fn parse_manifest_services(doc: &toml::Value, cwd: &Path, base_port: u16) -> Vec<RawService> {
    let mut out = Vec::new();
    let mut next_port = base_port;
    let Some(services) = doc.get("services") else {
        return out;
    };
    let mut entries: Vec<(String, &toml::Value)> = Vec::new();
    if let Some(tbl) = services.as_table() {
        for (name, val) in tbl {
            entries.push((name.clone(), val));
        }
    } else if let Some(arr) = services.as_array() {
        for val in arr {
            if let Some(name) = val.get("name").and_then(toml::Value::as_str) {
                entries.push((name.to_string(), val));
            }
        }
    }
    for (name, val) in entries {
        let subdir = val
            .get("root_dir")
            .or_else(|| val.get("dir"))
            .or_else(|| val.get("path"))
            .and_then(toml::Value::as_str);
        let dir = match subdir {
            Some(rel) if !rel.is_empty() => cwd.join(rel),
            _ => cwd.to_path_buf(),
        };
        let port = val
            .get("port")
            .and_then(toml::Value::as_integer)
            .and_then(|p| u16::try_from(p).ok())
            .unwrap_or_else(|| {
                let p = next_port;
                next_port = next_port.saturating_add(1);
                p
            });
        let command = val
            .get("dev_command")
            .or_else(|| val.get("start_command"))
            .or_else(|| val.get("command"))
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .or_else(|| detect_default_command(&dir))
            .unwrap_or_else(|| "echo 'set dev_command in sylphx.toml'".to_string());
        out.push(RawService {
            name,
            dir,
            command,
            port,
            env: extract_env_map(val.get("env")),
        });
    }
    out
}

fn extract_env_map(node: Option<&toml::Value>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(tbl) = node.and_then(toml::Value::as_table) else {
        return out;
    };
    for (k, v) in tbl {
        match v {
            toml::Value::String(s) => {
                out.insert(k.clone(), s.clone());
            }
            toml::Value::Integer(n) => {
                out.insert(k.clone(), n.to_string());
            }
            toml::Value::Boolean(b) => {
                out.insert(k.clone(), b.to_string());
            }
            _ => {}
        }
    }
    out
}

fn detect_default_command(dir: &Path) -> Option<String> {
    let pkg = dir.join("package.json");
    if let Ok(raw) = std::fs::read_to_string(&pkg) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&raw) {
            if json.pointer("/scripts/dev").is_some() {
                if dir.join("bun.lock").exists() || dir.join("bun.lockb").exists() {
                    return Some("bun run dev".into());
                }
                if dir.join("pnpm-lock.yaml").exists() {
                    return Some("pnpm run dev".into());
                }
                return Some("npm run dev".into());
            }
        }
    }
    if dir.join("Cargo.toml").exists() {
        return Some("cargo run".into());
    }
    None
}

pub(crate) fn parse_dotenv(raw: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
        let Some((k, v)) = body.split_once('=') else {
            continue;
        };
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        let val = v.trim();
        let unquoted = if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            val[1..val.len() - 1]
                .replace("\\n", "\n")
                .replace("\\r", "\r")
                .replace("\\\"", "\"")
                .replace("\\\\", "\\")
        } else if val.len() >= 2 && val.starts_with('\'') && val.ends_with('\'') {
            val[1..val.len() - 1].to_string()
        } else {
            val.to_string()
        };
        out.insert(key.to_string(), unquoted);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_dotenv_with_quotes_and_escapes() {
        let parsed = parse_dotenv(
            r#"
# comment
PORT=3000
export API_KEY="secret\"value\nline2"
PLAIN='hello world'
"#,
        );
        assert_eq!(parsed.get("PORT").map(String::as_str), Some("3000"));
        assert_eq!(
            parsed.get("API_KEY").map(String::as_str),
            Some("secret\"value\nline2")
        );
        assert_eq!(parsed.get("PLAIN").map(String::as_str), Some("hello world"));
    }

    #[test]
    fn builds_multi_service_plan_with_canonical_env_and_sibling_urls() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("sylphx.toml"),
            r#"
version = "2"
[env]
SHARED = "yes"

[services.api]
port = 8080
dev_command = "bun run api"

[services.web]
port = 3000
dev_command = "bun run web"
connect = ["api"]
"#,
        )
        .unwrap();
        std::fs::write(dir.path().join(".env.local"), "DATABASE_URL=postgres://local\n").unwrap();

        let plans = build_local_plan(dir.path(), 3000, ".env.local", &[]).unwrap();
        assert_eq!(plans.len(), 2);
        let web = plans.iter().find(|p| p.name == "web").unwrap();
        assert_eq!(web.port, 3000);
        assert_eq!(web.env.get("SYLPHX_ENV").map(String::as_str), Some("development"));
        assert_eq!(web.env.get("SYLPHX_SERVICE").map(String::as_str), Some("web"));
        assert_eq!(
            web.env.get("API_INTERNAL_URL").map(String::as_str),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(
            web.env.get("DATABASE_URL").map(String::as_str),
            Some("postgres://local")
        );
        assert_eq!(web.env.get("SHARED").map(String::as_str), Some("yes"));
    }

    #[test]
    fn dev_cli_flags_parse_cleanly() {
        let cmd = command();
        assert!(cmd
            .clone()
            .try_get_matches_from(["dev", "--pull", "--env", "staging", "--port", "4000", "--dry-run"])
            .is_ok());
    }
}
