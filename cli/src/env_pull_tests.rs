use super::*;

#[test]
fn reads_manifest_top_level_and_service_env_literals() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("sylphx.toml"),
        r#"
version = "2"
[env]
LOG_LEVEL = "info"
ENABLE_CACHE = true

[services.api.env]
LOG_LEVEL = "debug"
PORT = 8080
"#,
    )
    .unwrap();
    let top = read_manifest_env_literals(dir.path(), None);
    assert_eq!(top.get("LOG_LEVEL").map(String::as_str), Some("info"));
    assert_eq!(top.get("ENABLE_CACHE").map(String::as_str), Some("true"));

    let api = read_manifest_env_literals(dir.path(), Some("api"));
    assert_eq!(api.get("LOG_LEVEL").map(String::as_str), Some("debug"));
    assert_eq!(api.get("PORT").map(String::as_str), Some("8080"));
}

#[test]
fn reads_canonical_root_sylphx_toml_inline_object_env_and_skips_secrets() {
    let dir = tempfile::tempdir().unwrap();
    // Fixture shaped directly after repo root `/sylphx.toml` (v2 inline object form).
    std::fs::write(
        dir.path().join("sylphx.toml"),
        r#"
version = "2"

[env]
PLATFORM_STREAM_INVOKER_IO = { value = "1" }
PLATFORM_STREAM_INVOKER_CLAIM_MODE = { value = "sole_claim" }
HANDS_CHECK_RUN_URL = { from_secret = "HANDS_CHECK_RUN_URL" }
SYLPHX_TERMINATION_BATCH_SIZE = { value = "5" }
SYLPHX_TOKEN_AUDIENCE = { value = "platform" }
SYLPHX_APPLY_CLI_IMAGE = { value = "" }
CLOUDFLARE_SAAS_HOSTNAME_ALLOWANCE = { value = "100" }
DOMAIN_TERMINATED_ENV_TEARDOWN = { value = "delete" }
DOMAIN_TEARDOWN_KEEP_HOSTS = { value = "" }
DATABASE_URL = { from_resource = "database", attr = "database_url" }
LEGACY_FROM_REF = { from = "secret:LEGACY_FROM_REF" }
EXPLICIT_SECRET = { value = "must-never-leak", secret = true }
NON_BOOL_SECRET = { value = "must-never-leak", secret = "true" }
MIXED_SECRET = { value = "must-never-leak", from_secret = "MIXED_SECRET" }
NUMERIC_LITERAL = { value = 8080 }
BOOL_LITERAL = { value = true, secret = false }

[[services]]
name = "web-solid"
env_isolation = "strict"
env = []

[[services]]
name = "account-portal"
env_isolation = "strict"
env = ["IDENTITY_API", "IDENTITY_PORTAL_COOKIE_KEY", "RUST_LOG"]
"#,
    )
    .unwrap();

    let pulled = read_manifest_env_literals(dir.path(), Some("account-portal"));
    assert_eq!(
        pulled.get("PLATFORM_STREAM_INVOKER_IO").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        pulled
            .get("PLATFORM_STREAM_INVOKER_CLAIM_MODE")
            .map(String::as_str),
        Some("sole_claim")
    );
    assert_eq!(
        pulled
            .get("SYLPHX_TERMINATION_BATCH_SIZE")
            .map(String::as_str),
        Some("5")
    );
    assert_eq!(
        pulled.get("SYLPHX_TOKEN_AUDIENCE").map(String::as_str),
        Some("platform")
    );
    assert_eq!(
        pulled.get("SYLPHX_APPLY_CLI_IMAGE").map(String::as_str),
        Some("")
    );
    assert_eq!(
        pulled
            .get("CLOUDFLARE_SAAS_HOSTNAME_ALLOWANCE")
            .map(String::as_str),
        Some("100")
    );
    assert_eq!(
        pulled
            .get("DOMAIN_TERMINATED_ENV_TEARDOWN")
            .map(String::as_str),
        Some("delete")
    );
    assert_eq!(
        pulled.get("DOMAIN_TEARDOWN_KEEP_HOSTS").map(String::as_str),
        Some("")
    );
    assert_eq!(
        pulled.get("NUMERIC_LITERAL").map(String::as_str),
        Some("8080")
    );
    assert_eq!(pulled.get("BOOL_LITERAL").map(String::as_str), Some("true"));

    for forbidden in [
        "HANDS_CHECK_RUN_URL",
        "DATABASE_URL",
        "LEGACY_FROM_REF",
        "EXPLICIT_SECRET",
        "NON_BOOL_SECRET",
        "MIXED_SECRET",
    ] {
        assert!(
            !pulled.contains_key(forbidden),
            "secret or reference binding `{forbidden}` must not be emitted as a literal"
        );
    }
}

#[test]
fn reads_services_ai_subtable_env_and_environment_overrides() {
    let dir = tempfile::tempdir().unwrap();
    // Fixture shaped directly after `services/ai/sylphx.toml` (v1 sub-table object form).
    std::fs::write(
        dir.path().join("sylphx.toml"),
        r#"
version = "1"

[env.TOKIO_WORKER_THREADS]
value = "4"

[env.COMPUTE_TICK_RECEIPT_JWKS_URL]
value = "http://api.env-019fe93fc3e678f2b16e.svc.cluster.local/.well-known/compute-tick-receipt-jwks.json"

[env.PROVIDER_SECRET_ENCRYPTION_KEY]
from_secret = "PROVIDER_SECRET_ENCRYPTION_KEY"

[env.DATABASE_POOL_SHARE_BPS]
value = "8000"

[env.SYLPHX_EDGE_PRIVATE_PATH_MODE]
value = "enforce"

[environments.production.env.TICK_RECEIPT_AUDIENCE_ORIGINS]
value = "https://gateway.sylphx-ai-prod.svc.cluster.local"

[environments.production.env.AI_MONEY_INTERNAL_ORIGIN]
value = "http://api.sylphx-platform.svc.cluster.local"

[environments.production.env.AI_MONEY_PLATFORM_ORG]
value = "org_example_test"

[environments.production.env.AI_MONEY_USAGE_SERVICE_KEY]
from_secret = "AI_MONEY_USAGE_SERVICE_KEY"

[[services]]
name = "gateway"
env_isolation = "strict"
env = ["TOKIO_WORKER_THREADS", "DATABASE_POOL_SHARE_BPS", "PROVIDER_SECRET_ENCRYPTION_KEY"]
"#,
    )
    .unwrap();

    let base = read_manifest_env_literals(dir.path(), Some("gateway"));
    assert_eq!(
        base.get("TOKIO_WORKER_THREADS").map(String::as_str),
        Some("4")
    );
    assert_eq!(
        base.get("DATABASE_POOL_SHARE_BPS").map(String::as_str),
        Some("8000")
    );
    assert_eq!(
        base.get("SYLPHX_EDGE_PRIVATE_PATH_MODE")
            .map(String::as_str),
        Some("enforce")
    );
    assert!(!base.contains_key("PROVIDER_SECRET_ENCRYPTION_KEY"));
    assert!(!base.contains_key("AI_MONEY_INTERNAL_ORIGIN"));

    let prod = read_manifest_env_literals_for_env(dir.path(), Some("production"), Some("gateway"));
    assert_eq!(
        prod.get("TOKIO_WORKER_THREADS").map(String::as_str),
        Some("4")
    );
    assert_eq!(
        prod.get("TICK_RECEIPT_AUDIENCE_ORIGINS")
            .map(String::as_str),
        Some("https://gateway.sylphx-ai-prod.svc.cluster.local")
    );
    assert_eq!(
        prod.get("AI_MONEY_INTERNAL_ORIGIN").map(String::as_str),
        Some("http://api.sylphx-platform.svc.cluster.local")
    );
    assert_eq!(
        prod.get("AI_MONEY_PLATFORM_ORG").map(String::as_str),
        Some("org_example_test")
    );
    assert!(!prod.contains_key("AI_MONEY_USAGE_SERVICE_KEY"));
    assert!(!prod.contains_key("PROVIDER_SECRET_ENCRYPTION_KEY"));
}
