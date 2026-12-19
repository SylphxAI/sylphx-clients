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
