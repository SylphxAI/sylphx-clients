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
    std::fs::write(
        dir.path().join(".env.local"),
        "DATABASE_URL=postgres://local\n",
    )
    .unwrap();

    let plans = build_local_plan(dir.path(), 3000, ".env.local", &[]).unwrap();
    assert_eq!(plans.len(), 2);
    let web = plans.iter().find(|p| p.name == "web").unwrap();
    assert_eq!(web.port, 3000);
    assert_eq!(
        web.env.get("SYLPHX_ENV").map(String::as_str),
        Some("development")
    );
    assert_eq!(
        web.env.get("SYLPHX_SERVICE").map(String::as_str),
        Some("web")
    );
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
fn builds_local_plan_with_canonical_object_form_env_and_skips_secrets() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("sylphx.toml"),
        r#"
version = "2"

[env]
PLATFORM_STREAM_INVOKER_IO = { value = "1" }
SYLPHX_TOKEN_AUDIENCE = { value = "platform" }
SYLPHX_APPLY_CLI_IMAGE = { value = "" }
HANDS_CHECK_RUN_URL = { from_secret = "HANDS_CHECK_RUN_URL" }
DATABASE_URL = { from_resource = "database", attr = "database_url" }
EXPLICIT_SECRET = { value = "never-emit", secret = true }

[env.TOKIO_WORKER_THREADS]
value = "4"

[env.PROVIDER_SECRET_ENCRYPTION_KEY]
from_secret = "PROVIDER_SECRET_ENCRYPTION_KEY"

[environments.development.env]
SYLPHX_TOKEN_AUDIENCE = { value = "platform-dev" }
DEV_ONLY_FLAG = { value = true }

[services.api]
port = 8080
dev_command = "bun run api"

[services.api.env]
WORKER_CONCURRENCY = { value = 8 }
API_SECRET_REF = { from_secret = "API_SECRET_REF" }
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".env.local"),
        "TOKIO_WORKER_THREADS=2\nDATABASE_URL=postgres://local\n",
    )
    .unwrap();

    let plans = build_local_plan(dir.path(), 3000, ".env.local", &[]).unwrap();
    assert_eq!(plans.len(), 1);
    let api = &plans[0];
    assert_eq!(
        api.env
            .get("PLATFORM_STREAM_INVOKER_IO")
            .map(String::as_str),
        Some("1")
    );
    // [environments.development.env] overrides top-level [env]
    assert_eq!(
        api.env.get("SYLPHX_TOKEN_AUDIENCE").map(String::as_str),
        Some("platform-dev")
    );
    assert_eq!(
        api.env.get("DEV_ONLY_FLAG").map(String::as_str),
        Some("true")
    );
    assert_eq!(
        api.env.get("SYLPHX_APPLY_CLI_IMAGE").map(String::as_str),
        Some("")
    );
    // .env.local overrides manifest literal defaults
    assert_eq!(
        api.env.get("TOKIO_WORKER_THREADS").map(String::as_str),
        Some("2")
    );
    assert_eq!(
        api.env.get("DATABASE_URL").map(String::as_str),
        Some("postgres://local")
    );
    // service-level object-form literal is extracted while secret refs are omitted
    assert_eq!(
        api.env.get("WORKER_CONCURRENCY").map(String::as_str),
        Some("8")
    );
    for forbidden in [
        "HANDS_CHECK_RUN_URL",
        "EXPLICIT_SECRET",
        "PROVIDER_SECRET_ENCRYPTION_KEY",
        "API_SECRET_REF",
    ] {
        assert!(
            !api.env.contains_key(forbidden),
            "secret binding `{forbidden}` must not be injected from sylphx.toml"
        );
    }
}

#[test]
fn dev_cli_flags_parse_cleanly() {
    let cmd = command();
    assert!(cmd
        .clone()
        .try_get_matches_from([
            "dev",
            "--pull",
            "--env",
            "staging",
            "--port",
            "4000",
            "--dry-run",
        ])
        .is_ok());
}
