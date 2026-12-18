use super::protocol_problem;

/// A product-plane refusal names its reason in `error.status.message`
/// (`{"error": {"status": {"code": 6, "message": "<reason>"}, "code":
/// "redeploy_refused"}}`); the reason must reach `detail`, which the CLI
/// prints as `error: ETAG_MISMATCH (409): redeploy_refused: <reason>`.
#[test]
fn protocol_problem_keeps_the_reason_from_status_message() {
    let raw = serde_json::json!({
        "ok": false,
        "error": {
            "status": {"code": 6, "message": "commit_not_fully_built", "details": []},
            "code": "redeploy_refused"
        },
        "process": "sylphx-apps-api",
        "owner": "sylphx-apps-api/product"
    });
    let problem = protocol_problem(&raw, 409);
    assert_eq!(problem.code, "ETAG_MISMATCH");
    assert_eq!(problem.detail, "redeploy_refused: commit_not_fully_built");
}

/// `error.message` is the message when it is present; `error.status.message`
/// only fills in for it.
#[test]
fn protocol_problem_prefers_the_direct_error_message() {
    let raw = serde_json::json!({
        "error": {
            "code": "workspace_not_found",
            "message": "no such workspace",
            "status": {"message": "must not win"}
        }
    });
    let problem = protocol_problem(&raw, 404);
    assert_eq!(problem.detail, "workspace_not_found: no such workspace");
}

/// A body that names no message anywhere stays the code alone.
#[test]
fn protocol_problem_without_a_message_stays_the_code() {
    let raw = serde_json::json!({"error": {"code": "redeploy_refused"}});
    let problem = protocol_problem(&raw, 409);
    assert_eq!(problem.detail, "redeploy_refused");
}

#[test]
fn transport_kind_and_response_retry_after_helpers_work() {
    use super::{Error, HttpResponse, TransportErrorKind};
    assert_eq!(
        Error::Transport("[connect] refused".into()).transport_kind(),
        Some(TransportErrorKind::Connect)
    );
    assert_eq!(
        Error::Transport("[timeout] timed out".into()).transport_kind(),
        Some(TransportErrorKind::Timeout)
    );
    assert_eq!(
        Error::Transport("[io] eof".into()).transport_kind(),
        Some(TransportErrorKind::Io)
    );
    assert_eq!(Error::Decode("bad".into()).transport_kind(), None);

    let resp = HttpResponse {
        status: 429,
        request_id: None,
        body: br#"{"retry_after": 7}"#.to_vec(),
    };
    assert_eq!(resp.retry_after(), Some(std::time::Duration::from_secs(7)));
}

#[cfg(feature = "http")]
#[tokio::test]
async fn default_http_transport_refuses_redirects_without_forwarding_auth() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let server_hits = hits.clone();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            server_hits.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let resp = format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let transport = super::HttpTransport::builder()
        .base_url(format!("http://{addr}"))
        .api_key("sylphx_sk_secret_do_not_forward")
        .max_retries(0)
        .build()
        .unwrap();
    let client = super::Client::new(transport);
    let err = client
        .call::<serde_json::Value>(super::HttpRequest {
            method: "GET",
            path: "/v1/test".into(),
            query: Vec::new(),
            body: None,
            mutation: false,
            origin: None,
            effect_ids: false,
        })
        .await
        .unwrap_err();
    server.abort();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "redirect target must never be requested"
    );
    match err {
        super::Error::Api { status, .. } => assert_eq!(status, 307),
        other => panic!("expected Api error with status 307, got {other:?}"),
    }
}

#[cfg(feature = "http")]
#[tokio::test]
async fn call_with_idempotency_key_sends_caller_key_and_rejects_invalid() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 2048];
        let n = stream.read(&mut buf).await.unwrap();
        let req = String::from_utf8_lossy(&buf[..n]).to_string();
        let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"ok\":true}";
        stream.write_all(resp.as_bytes()).await.unwrap();
        req
    });

    let transport = super::HttpTransport::builder()
        .base_url(format!("http://{addr}"))
        .api_key("sylphx_sk_test")
        .max_retries(0)
        .build()
        .unwrap();
    let client = super::Client::new(transport);
    let req = super::HttpRequest {
        method: "POST",
        path: "/v1/charges".into(),
        query: Vec::new(),
        body: Some(serde_json::json!({"amount": 100})),
        mutation: true,
        origin: None,
        effect_ids: false,
    };

    assert!(matches!(
        client
            .call_with_idempotency_key::<serde_json::Value>(req.clone(), " bad ")
            .await,
        Err(super::Error::InvalidArgument(_))
    ));

    let body: serde_json::Value = client
        .call_with_idempotency_key(req, "attempt-42")
        .await
        .unwrap();
    assert_eq!(body["ok"], serde_json::json!(true));
    let raw = server.await.unwrap();
    assert!(
        raw.to_ascii_lowercase()
            .contains("idempotency-key: attempt-42\r\n"),
        "expected caller Idempotency-Key header, got:\n{raw}"
    );
}

#[cfg(feature = "http")]
#[tokio::test]
async fn retry_chain_preserves_one_identity_and_body() {
    use super::{Error, HttpRequest, HttpTransport};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = HttpTransport::builder()
        .base_url(format!("http://{}", listener.local_addr().unwrap()))
        .max_retries(4)
        .timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();
    let request = HttpRequest {
        method: "POST",
        path: "/v1/test".into(),
        query: vec![],
        body: Some(serde_json::json!({"value":42})),
        mutation: true,
        origin: None,
        effect_ids: false,
    };
    let mut keys = [
        ("iDemPotency-Key".into(), "Case-Sensitive".into()),
        ("Sylphx-Effect-Id".into(), "other".into()),
    ];
    assert!(matches!(
        transport.send_with_headers(request.clone(), &keys).await,
        Err(Error::InvalidArgument(_))
    ));
    keys[1].1 = keys[0].1.clone();
    let server = tokio::spawn(async move {
        for status in [429, 502, 503, 504, 200] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            let mut identities = vec![];
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    let name = name.to_ascii_lowercase();
                    if matches!(name.as_str(), "idempotency-key" | "sylphx-effect-id") {
                        assert_eq!(value.trim(), "Case-Sensitive");
                        identities.push(name);
                    }
                }
            }
            identities.sort();
            assert_eq!(identities, ["idempotency-key", "sylphx-effect-id"]);
            let expected = br#"{"value":42}"#;
            let mut body = [0; 12];
            reader.read_exact(&mut body).await.unwrap();
            assert_eq!(&body, expected);
            let wire = format!("HTTP/1.1 {status} Test\r\nRetry-After: 0\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            reader.get_mut().write_all(wire.as_bytes()).await.unwrap();
        }
    });
    let response = transport.send_with_headers(request, &keys).await.unwrap();
    assert_eq!(response.status, 200);
    server.await.unwrap();
}
