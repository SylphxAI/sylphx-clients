use super::*;

#[tokio::test]
async fn agents_run_reports_missing_request_fields_and_runtime_handle_source() {
    let sb = Sandbox::new("agents-run-missing");
    let (url, log) = serve(vec![]).await;
    let agent = format!("{ENV}/agents/agent_a");
    std::fs::write(sb.dir.join("run.yaml"), "agent_version: v1\nmessage: {}\n").unwrap();
    let out = run(
        &sb,
        &url,
        &[
            "agents",
            "run",
            &agent,
            "--from-file",
            "run.yaml",
            "--agent-session-id",
            "session_a",
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--from-file run.yaml: missing required request fields: completion (or --completion), runtime_credential_handle (or --runtime-credential-handle)"), "{err}");
    assert!(
        err.contains("agents capture-credential")
            && err.contains("--purpose runtime --allowed-tools runtime_api"),
        "{err}"
    );

    let out = run(
        &sb,
        &url,
        &[
            "agents",
            "run",
            &agent,
            "--runtime-credential-handle",
            "opaque-test-handle",
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(
            "missing required flags: --agent-version, --agent-session-id, --message, --completion"
        ),
        "{err}"
    );
    assert!(
        !err.contains("opaque-test-handle") && !err.contains("runtime_api"),
        "{err}"
    );

    let out = run(&sb, &url, &["agents", "run", "--help"]).await;
    assert_success(&out);
    assert!(String::from_utf8_lossy(&out.stdout).contains("runtime_api"));
    assert!(log.lock().is_empty());
}
