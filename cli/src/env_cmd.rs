//! `sylphx env`: environment variable & secret management porcelain on top
//! of Sylphx Secrets (`secrets.secrets.*` and `secrets.secret_versions.*`).

use std::io::Read;

use base64::Engine as _;
use clap::{Arg, ArgAction, ArgMatches, Command};
use serde_json::{json, Value};
use sylphx::{Client, Error};

use crate::env_pull;
use crate::output::{self, Format};
use crate::{confirm, names, Defaults, Failure};

const SECRET_PATTERN: &str = "orgs/{org}/projects/{project}/envs/{env}/secrets/{secret}";

fn env_arg() -> Arg {
    Arg::new("env")
        .long("env")
        .value_name("NAME")
        .help("Environment slug (production, staging, development) or full orgs/.../envs/... path")
}

/// Build the `sylphx env` command tree.
pub fn command() -> Command {
    Command::new("env")
        .about("Manage environment variables and secrets")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("ls")
                .visible_alias("list")
                .about("List environment variables and secrets in the linked environment")
                .arg(env_arg()),
        )
        .subcommand(
            Command::new("get")
                .about("Read the current value of an environment secret")
                .arg(
                    Arg::new("key")
                        .required(true)
                        .value_name("KEY")
                        .help("Secret name or full resource path"),
                )
                .arg(
                    Arg::new("version")
                        .long("version")
                        .value_name("VERSION")
                        .help("Specific version id or full resource name; default: latest"),
                )
                .arg(env_arg()),
        )
        .subcommand(
            Command::new("set")
                .about("Create or update an environment variable or secret")
                .arg(
                    Arg::new("key")
                        .required(true)
                        .value_name("KEY")
                        .help("Environment variable name (e.g. DATABASE_URL)"),
                )
                .arg(
                    Arg::new("value")
                        .value_name("VALUE")
                        .help("Secret value, or `-` to read from standard input"),
                )
                .arg(
                    Arg::new("stdin")
                        .long("stdin")
                        .action(ArgAction::SetTrue)
                        .help("Read the secret value from standard input"),
                )
                .arg(env_arg()),
        )
        .subcommand(
            Command::new("rm")
                .visible_aliases(["delete", "unset"])
                .about("Remove an environment secret from the linked environment")
                .arg(
                    Arg::new("key")
                        .required(true)
                        .value_name("KEY")
                        .help("Secret name or full resource path"),
                )
                .arg(env_arg()),
        )
        .subcommand(
            Command::new("pull")
                .about("Write decrypted environment secrets and manifest defaults in .env format")
                .arg(
                    Arg::new("file").value_name("FILE").help(
                        "Destination file path (e.g. .env.local, or `-` / omitted for stdout)",
                    ),
                )
                .arg(
                    Arg::new("service")
                        .long("service")
                        .value_name("NAME")
                        .help("Also merge [services.<name>.env] defaults from local sylphx.toml"),
                )
                .arg(
                    Arg::new("with-token")
                        .long("with-token")
                        .action(ArgAction::SetTrue)
                        .help("Mint a short-lived local dev SYLPHX_SECRET_URL for BaaS SDK calls"),
                )
                .arg(env_arg()),
        )
}

async fn resolve_env(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
) -> Result<String, Failure> {
    env_pull::resolve_env_arg(
        client,
        sub.get_one::<String>("env").map(String::as_str),
        org,
    )
    .await
}

async fn resolve_secret_name(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
    key: &str,
) -> Result<String, Failure> {
    if key.starts_with("orgs/") {
        return names::resolve(client, key).await;
    }
    if let Some(env_flag) = sub.get_one::<String>("env") {
        let env = env_pull::resolve_env_arg(client, Some(env_flag.as_str()), org).await?;
        return Ok(format!("{env}/secrets/{key}"));
    }
    let mut defaults = Defaults {
        client,
        link: None,
        org: org.map(str::to_owned),
    };
    defaults.name(key, SECRET_PATTERN).await
}

pub(crate) fn secret_short_name(resource_name: &str) -> &str {
    resource_name.rsplit('/').next().unwrap_or(resource_name)
}

fn resolve_version_name(secret_name: &str, version: Option<&str>) -> Result<String, Failure> {
    let raw = version
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            Failure::Refused(format!(
                "secret `{}` has no active version yet; set one with `sylphx env set {} <value>`",
                secret_short_name(secret_name),
                secret_short_name(secret_name)
            ))
        })?;
    if raw.starts_with("orgs/") {
        Ok(raw.to_string())
    } else {
        Ok(format!("{secret_name}/secret_versions/{raw}"))
    }
}

fn decode_payload(encoded: &str) -> Result<String, Failure> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| Failure::Refused("secret response carried invalid base64 payload".into()))?;
    String::from_utf8(bytes)
        .map_err(|_| Failure::Refused("secret payload is binary, not UTF-8 text".into()))
}

pub(crate) fn format_dotenv_line(key: &str, value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '#' | '"' | '\'' | '\\' | '$'));
    if !needs_quotes {
        return format!("{key}={value}");
    }
    let escaped = value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r");
    format!("{key}=\"{escaped}\"")
}

pub(crate) async fn list_all_secrets(client: &Client, env: &str) -> Result<Vec<Value>, Failure> {
    let mut items = Vec::new();
    let mut token = String::new();
    loop {
        let mut req = json!({ "parent": env, "page_size": 100 });
        if !token.is_empty() {
            req["page_token"] = Value::String(token.clone());
        }
        let page = client.invoke("secrets.secrets.list", req).await?;
        if let Some(arr) = page.get("secrets").and_then(Value::as_array) {
            items.extend(arr.iter().cloned());
        }
        token = page
            .get("next_page_token")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if token.is_empty() {
            break;
        }
    }
    Ok(items)
}

pub(crate) async fn access_secret_value(
    client: &Client,
    version_name: &str,
) -> Result<String, Failure> {
    let res = client
        .invoke(
            "secrets.secret_versions.access",
            json!({ "name": version_name }),
        )
        .await?;
    let encoded = res
        .get("payload")
        .and_then(Value::as_str)
        .unwrap_or_default();
    decode_payload(encoded)
}

/// Dispatch `sylphx env <subcommand>`.
pub async fn run(
    client: &Client,
    sub: &ArgMatches,
    org: Option<&str>,
    format: Format,
    yes: bool,
) -> Result<(), Failure> {
    let (verb, vm) = sub.subcommand().expect("subcommand_required");
    match verb {
        "ls" => {
            let env = resolve_env(client, vm, org).await?;
            let secrets = list_all_secrets(client, &env).await?;
            let payload = json!({ "secrets": secrets });
            println!("{}", output::render(&payload, format));
            Ok(())
        }
        "get" => {
            let key = vm.get_one::<String>("key").expect("required");
            let secret_name = resolve_secret_name(client, vm, org, key).await?;
            let version_name = match vm.get_one::<String>("version") {
                Some(v) => resolve_version_name(&secret_name, Some(v))?,
                None => {
                    let meta = client
                        .invoke("secrets.secrets.get", json!({ "name": secret_name }))
                        .await?;
                    let latest = meta
                        .pointer("/status/latest_version")
                        .and_then(Value::as_str);
                    resolve_version_name(&secret_name, latest)?
                }
            };
            let value = access_secret_value(client, &version_name).await?;
            match format {
                Format::Json | Format::Yaml => {
                    let out = json!({
                        "name": secret_name,
                        "key": secret_short_name(&secret_name),
                        "version": version_name,
                        "value": value,
                    });
                    println!("{}", output::render(&out, format));
                }
                Format::Name => println!("{secret_name}"),
                Format::Table => println!("{value}"),
            }
            Ok(())
        }
        "set" => {
            let key = vm.get_one::<String>("key").expect("required");
            let use_stdin = vm.get_flag("stdin")
                || vm.get_one::<String>("value").map(String::as_str) == Some("-");
            let raw_value = if use_stdin {
                let mut buf = String::new();
                std::io::stdin()
                    .read_to_string(&mut buf)
                    .map_err(|e| Failure::Usage(format!("reading value from stdin: {e}")))?;
                buf.trim_end_matches(&['\r', '\n'][..]).to_string()
            } else {
                vm.get_one::<String>("value").cloned().ok_or_else(|| {
                    Failure::Usage(
                        "pass VALUE, `-`, or `--stdin` to set an environment variable".into(),
                    )
                })?
            };
            let env = resolve_env(client, vm, org).await?;
            let secret_name = if key.starts_with("orgs/") {
                names::resolve(client, key).await?
            } else {
                format!("{env}/secrets/{key}")
            };
            let secret_id = secret_short_name(&secret_name);
            let parent = secret_name
                .rsplit_once("/secrets/")
                .map(|(p, _)| p.to_string())
                .unwrap_or(env);
            match client
                .invoke(
                    "secrets.secrets.create",
                    json!({
                        "parent": parent,
                        "secret_id": secret_id,
                        "secret": { "spec": {} },
                    }),
                )
                .await
            {
                Ok(_) => {}
                Err(Error::Api { code, status, .. })
                    if status == 409 || code.as_str() == "RESOURCE_ALREADY_EXISTS" => {}
                Err(e) => return Err(e.into()),
            }
            let encoded = base64::engine::general_purpose::STANDARD.encode(raw_value.as_bytes());
            let version = client
                .invoke(
                    "secrets.secret_versions.create",
                    json!({
                        "parent": secret_name,
                        "secret_version": { "payload": encoded },
                    }),
                )
                .await?;
            match format {
                Format::Json | Format::Yaml => println!("{}", output::render(&version, format)),
                Format::Name => println!(
                    "{}",
                    version
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or(secret_name.as_str())
                ),
                Format::Table => {
                    let v = version
                        .get("name")
                        .and_then(Value::as_str)
                        .and_then(|n| n.rsplit('/').next())
                        .unwrap_or("new");
                    println!("Set {secret_id} (version {v}).");
                }
            }
            Ok(())
        }
        "rm" => {
            let key = vm.get_one::<String>("key").expect("required");
            let secret_name = resolve_secret_name(client, vm, org, key).await?;
            if !yes {
                confirm(&format!(
                    "Delete secret `{}`?",
                    secret_short_name(&secret_name)
                ))?;
            }
            client
                .invoke("secrets.secrets.delete", json!({ "name": secret_name }))
                .await?;
            match format {
                Format::Json => println!("{}", json!({ "deleted": secret_name })),
                Format::Yaml => println!("deleted: {secret_name}"),
                Format::Name => println!("{secret_name}"),
                Format::Table => println!("Deleted {}.", secret_short_name(&secret_name)),
            }
            Ok(())
        }
        "pull" => env_pull::run_pull(client, vm, org, format).await,
        other => Err(Failure::Usage(format!("unknown env command `{other}`"))),
    }
}

pub(crate) fn write_env_file(path: &str, bytes: &[u8]) -> Result<(), Failure> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| Failure::Usage(format!("{path}: {e}")))?;
        f.write_all(bytes)
            .map_err(|e| Failure::Usage(format!("{path}: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).map_err(|e| Failure::Usage(format!("{path}: {e}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotenv_formatting_quotes_special_values_only() {
        assert_eq!(format_dotenv_line("PORT", "3000"), "PORT=3000");
        assert_eq!(format_dotenv_line("EMPTY", ""), "EMPTY=\"\"");
        assert_eq!(
            format_dotenv_line("GREETING", "hello world"),
            "GREETING=\"hello world\""
        );
        assert_eq!(
            format_dotenv_line("PRIVATE_KEY", "line1\nline2"),
            "PRIVATE_KEY=\"line1\\nline2\""
        );
        assert_eq!(format_dotenv_line("NOTE", "a#b"), "NOTE=\"a#b\"");
    }

    #[test]
    fn base64_payload_decoding_validates_utf8() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("s3cr3t");
        assert_eq!(decode_payload(&encoded).unwrap(), "s3cr3t");
        assert!(decode_payload("not-valid-base64!").is_err());
    }

    #[test]
    fn version_resolution_accepts_short_and_full_names() {
        let secret = "orgs/o/projects/p/envs/e/secrets/DATABASE_URL";
        assert_eq!(
            resolve_version_name(secret, Some("2")).unwrap(),
            "orgs/o/projects/p/envs/e/secrets/DATABASE_URL/secret_versions/2"
        );
        assert_eq!(
            resolve_version_name(
                secret,
                Some("orgs/o/projects/p/envs/e/secrets/DATABASE_URL/secret_versions/3")
            )
            .unwrap(),
            "orgs/o/projects/p/envs/e/secrets/DATABASE_URL/secret_versions/3"
        );
        assert!(resolve_version_name(secret, None).is_err());
    }

    #[test]
    fn env_subcommands_parse_cleanly() {
        let cmd = command();
        assert!(cmd.clone().try_get_matches_from(["env", "ls"]).is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["env", "get", "DATABASE_URL", "--version", "1"])
            .is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["env", "set", "DATABASE_URL", "postgres://..."])
            .is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["env", "set", "API_KEY", "--stdin"])
            .is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["env", "rm", "OLD_VAR"])
            .is_ok());
        assert!(cmd
            .clone()
            .try_get_matches_from(["env", "pull", ".env.local"])
            .is_ok());
    }
}
