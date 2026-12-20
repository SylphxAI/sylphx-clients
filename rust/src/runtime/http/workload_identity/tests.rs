use super::*;

#[test]
fn parses_secret_url_and_bare_tokens() {
    let demo = ["sylphx", "sk", "demo"].join("_");
    let parsed = parse_secret_url(&format!("sylphx://{demo}@edge.sylphx.com")).unwrap();
    assert_eq!(parsed.api_key, demo);
    assert_eq!(parsed.base_url.as_deref(), Some("https://edge.sylphx.com"));

    let local = parse_secret_url(&format!("http://{demo}@127.0.0.1:8080")).unwrap();
    assert_eq!(local.api_key, demo);
    assert_eq!(local.base_url.as_deref(), Some("http://127.0.0.1:8080"));

    let bare = parse_secret_url(&demo).unwrap();
    assert_eq!(bare.api_key, demo);
    assert_eq!(bare.base_url, None);
}

#[test]
fn decodes_grpc_spiffe_jwt_svid_frame() {
    let jwt = ["header", "payload", "sig"].join(".");
    let svid_msg = encode_protobuf_string(2, &jwt);
    let mut resp_msg = Vec::new();
    resp_msg.push((1 << 3) | 2);
    resp_msg.push(svid_msg.len() as u8);
    resp_msg.extend_from_slice(&svid_msg);
    let mut frame = vec![0u8];
    frame.extend_from_slice(&(resp_msg.len() as u32).to_be_bytes());
    frame.extend_from_slice(&resp_msg);
    assert_eq!(decode_first_jwt_svid(&frame).as_deref(), Some(jwt.as_str()));
}

#[test]
fn parses_server_expires_in_and_redacts_debug_output() {
    assert_eq!(
        parse_response_ttl(&serde_json::json!({ "expires_in": 300 })).unwrap(),
        Duration::from_secs(300)
    );
    assert_eq!(
        parse_response_ttl(&serde_json::json!({ "expires_in": 99_999 })).unwrap(),
        MAX_TOKEN_TTL
    );
    assert_eq!(
        parse_response_ttl(&serde_json::json!({})).unwrap(),
        DEFAULT_TOKEN_TTL
    );
    assert!(parse_response_ttl(&serde_json::json!({ "expires_in": 0 })).is_err());
    assert!(parse_response_ttl(&serde_json::json!({ "expires_in": -5 })).is_err());

    let provider = WorkloadIdentityProvider {
        socket_path: Some("/spiffe-workload-api/spire-agent.sock".into()),
        jwt_file: None,
        inline_jwt: Some("secret-inline-jwt-value".into()),
        services: vec!["ai".into()],
        cache: Arc::new(tokio::sync::Mutex::new(Some(CachedWorkloadToken {
            api_key: "secret-exchanged-token-value".into(),
            environment: Some("orgs/o/projects/p/envs/e".into()),
            refresh_at: Instant::now() + Duration::from_secs(240),
        }))),
    };
    let dbg = format!("{provider:?}");
    assert!(!dbg.contains("secret-inline-jwt-value"));
    assert!(!dbg.contains("secret-exchanged-token-value"));
    assert!(dbg.contains("has_inline_jwt: true"));
}

#[tokio::test]
async fn honors_short_expires_in_rotates_and_rejects_echoed_svid() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_bg = Arc::clone(&calls);
    let server = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let calls = Arc::clone(&calls_bg);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let body = match n {
                    0 => serde_json::json!({
                        "access_token": "wtk_first",
                        "expires_in": 1,
                    }),
                    1 => serde_json::json!({
                        "api_key": "wtk_second",
                        "expires_in": 300,
                    }),
                    _ => serde_json::json!({
                        "api_key": "subject.jwt.svid",
                        "expires_in": 300,
                    }),
                }
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });

    let http = reqwest::Client::new();
    let base = format!("http://{addr}");
    let provider = WorkloadIdentityProvider {
        socket_path: None,
        jwt_file: None,
        inline_jwt: Some("subject.jwt.svid".into()),
        services: vec!["ai".into()],
        cache: Arc::new(tokio::sync::Mutex::new(None)),
    };

    let first = provider.resolve(&http, &base).await.unwrap();
    assert_eq!(first, "wtk_first");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // With expires_in=1s, skew=250ms => refreshes after 750ms (would have stayed stale for 540s before!).
    tokio::time::sleep(Duration::from_millis(850)).await;
    let second = provider.resolve(&http, &base).await.unwrap();
    assert_eq!(second, "wtk_second");
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Fresh provider hitting response #2 (echoed subject SVID) must fail closed.
    let echo_provider = WorkloadIdentityProvider {
        socket_path: None,
        jwt_file: None,
        inline_jwt: Some("subject.jwt.svid".into()),
        services: vec!["ai".into()],
        cache: Arc::new(tokio::sync::Mutex::new(None)),
    };
    assert!(echo_provider.resolve(&http, &base).await.is_err());

    server.abort();
}
