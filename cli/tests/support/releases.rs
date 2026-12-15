use super::*;

/// Admission's done Operation does not mean the Release is serving. Both
/// porcelain writes must read the Release's current live pointer before exit 0.
#[tokio::test(flavor = "multi_thread")]
async fn release_writes_follow_their_recorded_release_until_it_serves() {
    for verb in ["deploy", "rollback"] {
        let sb = Sandbox::new(&format!("release-{verb}"));
        let name = format!("{ENV}/releases/rel_new");
        let release = json!({
            "name": name,
            "status": {"state": "live", "current_release": name,
                "served_hostnames": ["app.example.com"]}
        });
        let (url, log) = serve(vec![
            (200, json!({"done": true, "response": {"name": name}})),
            (200, release.clone()),
        ])
        .await;
        let args = if verb == "deploy" {
            vec!["deploy", "--redeploy", "-o", "json"]
        } else {
            vec!["rollback", "--to", "rel_old", "--yes", "-o", "json"]
        };
        let out = run(&sb, &url, &args).await;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(printed, release);
        let log = log.lock();
        assert_eq!(log.len(), 2);
        assert!(log[0]
            .line
            .starts_with(&format!("POST /v1/{ENV}/releases:{verb} ")));
        assert!(log[0].head.to_lowercase().contains("idempotency-key:"));
        let body: Value = serde_json::from_str(&log[0].body).unwrap();
        if verb == "rollback" {
            assert_eq!(body["release"], format!("{ENV}/releases/rel_old"));
        } else {
            assert_eq!(body["commit"], "");
        }
        assert!(log[1].line.starts_with(&format!("GET /v1/{name} ")));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn static_upload_sends_only_missing_blobs_then_follows_the_release() {
    const HASH: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    for cached in [false, true] {
        let sb = Sandbox::new(&format!("static-{cached}"));
        let root = sb.dir.join("dist");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        for path in ["nested/file", "index.html"] {
            std::fs::write(root.join(path), b"abc").unwrap();
        }
        let name = format!("{ENV}/releases/rel_new");
        let release = json!({"name":name,"status":{"state":"live","current_release":name}});
        let missing = if cached { vec![] } else { vec![HASH] };
        let mut responses = vec![(
            200,
            json!({"name":format!("{ENV}/static_uploads/up_a"),"uid":"up_a","missing_hashes":missing}),
        )];
        let mut expected = vec![(
            "static_uploads:planStaticUpload",
            json!({"files":[{"path":"index.html","sha256":HASH,"size":3},{"path":"nested/file","sha256":HASH,"size":3}]}),
        )];
        if !cached {
            responses.push((200, json!({"sha256":HASH})));
            expected.push((
                "static_uploads:uploadStaticBlob",
                json!({"upload_id":"up_a","sha256":HASH,"content_base64":"YWJj"}),
            ));
        }
        responses.extend([
            (200, json!({"static_manifest_digest":"manifest"})),
            (200, json!({"done":true,"response":{"name":name}})),
            (200, release.clone()),
        ]);
        expected.extend([
            (
                "static_uploads:sealStaticUpload",
                json!({"upload_id":"up_a"}),
            ),
            (
                "releases:deploy",
                json!({"static_manifest_digest":"manifest"}),
            ),
        ]);
        let (url, log) = serve(responses).await;
        let mut args = vec!["deploy"];
        if cached {
            args.push("--dir");
        }
        args.extend(["./dist", "-o", "json"]);
        let out = run(&sb, &url, &args).await;
        assert_success(&out);
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            release
        );
        let requests = log.lock();
        assert_eq!(requests.len(), expected.len() + 1);
        for (request, (suffix, body)) in requests.iter().zip(expected) {
            assert_eq!(request.line, format!("POST /v1/{ENV}/{suffix} HTTP/1.1"));
            assert_eq!(serde_json::from_str::<Value>(&request.body).unwrap(), body);
        }
        assert_eq!(
            requests.last().unwrap().line,
            format!("GET /v1/{name} HTTP/1.1")
        );
    }
}
