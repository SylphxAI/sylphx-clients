#[cfg(feature = "http")]
use std::time::Duration;

#[cfg(feature = "http")]
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine as _};
#[cfg(feature = "http")]
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};
#[cfg(feature = "http")]
use sylphx::auth::verify::Jwk;
use sylphx::{Client, Error, HttpRequest, HttpResponse, Transport};
use sylphx_keel::ports::*;
use sylphx_keel::*;

const ENV: &str = "orgs/o/projects/p/envs/e";

#[cfg(feature = "http")]
fn jwk(kid: &str, seed: u8) -> Jwk {
    let key = SigningKey::from_bytes(&[seed; 32]).verifying_key();
    serde_json::from_value(json!({
        "kid": kid,
        "kty": "OKP",
        "alg": "EdDSA",
        "crv": "Ed25519",
        "x": B64.encode(key.to_bytes()),
    }))
    .unwrap()
}

#[cfg(feature = "http")]
fn keys() -> KeySet {
    KeySet {
        keys: vec![jwk("old", 1), jwk("new", 7)],
    }
}

fn purchase() -> Purchase<'static> {
    Purchase {
        user_id: "u1",
        product_id: "annual",
        store: Store::AppStore,
        bundle_or_package: "app",
    }
}

#[cfg(feature = "http")]
fn verifier() -> GrantVerifier {
    GrantVerifier::new(keys(), "e", vec!["monthly".into(), "annual".into()])
}

struct Mock {
    method: &'static str,
    path: &'static str,
    query: Vec<(String, String)>,
    body: Value,
    response: Value,
    status: u16,
}

impl Transport for Mock {
    async fn send(&self, r: HttpRequest) -> Result<HttpResponse, Error> {
        assert_eq!(r.method, self.method);
        assert_eq!(r.path, self.path);
        assert_eq!(r.query, self.query);
        assert_eq!(r.body.unwrap_or_default(), self.body);
        Ok(HttpResponse {
            status: self.status,
            body: self.response.to_string().into_bytes(),
            request_id: None,
        })
    }
}

fn mock(path: &'static str, body: Value, response: Value) -> Services<Mock> {
    let method = if body.is_null() { "GET" } else { "POST" };
    Services::new(
        Client::new(Mock {
            method,
            path,
            query: vec![],
            body,
            response,
            status: 200,
        }),
        ENV.into(),
    )
}

#[tokio::test]
async fn fail_closed_validation_on_empty_inputs() {
    let empty_parent = Services::new(
        Client::new(Mock {
            method: "POST",
            path: "/unused",
            query: vec![],
            body: Value::Null,
            response: json!({}),
            status: 200,
        }),
        "   ".into(),
    );
    assert!(empty_parent.snapshot().await.is_err());
    assert!(empty_parent.emit(&[json!({"name": "x"})]).await.is_err());
    assert!(empty_parent.capture(json!({})).await.is_err());
    assert!(empty_parent.record(json!({})).await.is_err());
    assert!(empty_parent.evaluate(&["f"], json!({})).await.is_err());
    assert!(empty_parent.validate(purchase(), "tx").await.is_err());
    assert!(empty_parent.entitled("u1", "pro").await.is_err());

    let svc = mock("/unused", Value::Null, json!({}));
    assert!(svc.emit(&[]).await.is_err());
    assert!(svc.emit_batch(&AnalyticsBatch::default()).await.is_err());
    assert!(svc.batch_ingest_usage(&[]).await.is_err());
    assert!(svc.complete("", "hi").await.is_err());
    assert!(svc.complete("m", "   ").await.is_err());
    assert!(svc
        .generate(&GenerateRequest::new("m", vec![]))
        .await
        .is_err());
    assert!(svc.capture_report(&CrashReport::default()).await.is_err());
}

#[cfg(feature = "http")]
#[test]
fn live_verifiers_construct_with_default_and_custom_policies() {
    let _auth = LiveAuth::new(Expect::issuer(OidcEndpoints::DEFAULT_ISSUER).audience("title"));
    let _auth_custom = LiveAuth::with_jwks_url(
        Expect::issuer("https://staging.sylphx.com").audience("title"),
        OidcEndpoints::for_issuer("https://staging.sylphx.com").jwks_uri,
    );
    let _grant = LiveGrantVerifier::new("env_1", vec!["pro".into()]);
    let _grant_custom = LiveGrantVerifier::with_jwks_url(
        verifier().with_leeway(Duration::from_secs(30)),
        "https://staging.sylphx.com/v1/money/jwks.json",
    );
}

#[tokio::test]
async fn typed_finops_experiments_config_telemetry_crash_and_ai() {
    let typed_usage = UsageRecord {
        subject: UsageSubject::EndUser("u1".into()),
        subject_proof: "proof-1".into(),
        actor_proof: Some("actor-1".into()),
        meter: "ai.tokens".into(),
        quantity: 4200,
        occurred_time: "2026-12-18T14:00:00Z".into(),
    };
    mock(
        "/v1/orgs/o/projects/p/envs/e/usage_events",
        json!({
            "subject": {"end_user": "u1"},
            "subject_proof": "proof-1",
            "actor_proof": "actor-1",
            "meter": "ai.tokens",
            "quantity": "4200",
            "occurred_time": "2026-12-18T14:00:00Z"
        }),
        json!({"uid": "uevt_1"}),
    )
    .record_usage(&typed_usage)
    .await
    .unwrap();

    let ev = json!({
        "event_id": "evt-batch-1",
        "subject": {"end_user": "u1"},
        "meter": "ai.tokens",
        "quantity": "10",
        "occurred_time": "2026-12-18T14:00:00Z"
    });
    let expected_wire = json!({"usage_events": [ev]});
    // Contract proof against the real generated money-api request struct (prevents mock drift).
    let decoded: sylphx::money::BatchIngestUsageEventsRequest = serde_json::from_value(json!({
        "parent": "orgs/o/projects/p/envs/e",
        "usage_events": [ev]
    }))
    .expect("wire payload must deserialize into money-api BatchIngestUsageEventsRequest");
    assert_eq!(decoded.usage_events.len(), 1);
    assert_eq!(decoded.usage_events[0].event_id, "evt-batch-1");
    assert_eq!(decoded.usage_events[0].meter, "ai.tokens");
    assert_eq!(decoded.usage_events[0].quantity, 10);
    mock(
        "/v1/orgs/o/projects/p/envs/e/usage_events:batchIngest",
        expected_wire,
        json!({"results":[{"event_id":"evt-batch-1","status":"INGESTED"}]}),
    )
    .batch_ingest_usage(&[ev])
    .await
    .unwrap();

    let evals = mock(
        "/v1/orgs/o/projects/p/envs/e/config_flags:evaluate",
        json!({"context":{"user_id":"u","attributes":{"tier":"pro"}},"config_flags":["paywall_v2"]}),
        json!({"evaluations":[{"config_flag":"paywall_v2","value":"variant_b","reason":"SPLIT","rule_index":1}]}),
    )
    .evaluate_typed(
        &["paywall_v2"],
        &EvaluationContext {
            user_id: "u".into(),
            anonymous_id: String::new(),
            attributes: Some(json!({"tier":"pro"})),
        },
    )
    .await
    .unwrap();
    assert_eq!(evals.len(), 1);
    assert_eq!(evals[0].config_flag, "paywall_v2");
    assert_eq!(evals[0].value, json!("variant_b"));
    assert_eq!(evals[0].rule_index, Some(1));

    let cond_svc = Services::new(
        Client::new(Mock {
            method: "GET",
            path: "/v1/orgs/o/projects/p/envs/e/config_flags:snapshot",
            query: vec![("if_none_match".into(), "etag-42".into())],
            body: Value::Null,
            response: json!({"etag":"etag-42","not_modified":true,"poll_interval":"30s"}),
            status: 200,
        }),
        ENV.into(),
    );
    let snap = cond_svc
        .snapshot_if_none_match(Some("etag-42"))
        .await
        .unwrap();
    assert!(snap.not_modified);
    assert_eq!(snap.etag, "etag-42");

    mock(
        "/v1/orgs/o/projects/p/envs/e/analytics_events:batch",
        json!({
            "events":[{
                "event_id":"0194-uuid",
                "name":"level_clear",
                "timestamp":"2026-12-18T14:00:00Z",
                "anon_id":"anon-1",
                "user_id":"u1"
            }],
            "sent_time":"2026-12-18T14:00:01Z",
            "consent":"ANALYTICS_CONSENT_GRANTED"
        }),
        json!({"results":[]}),
    )
    .emit_batch(&AnalyticsBatch {
        events: vec![AnalyticsEventInput {
            event_id: "0194-uuid".into(),
            name: "level_clear".into(),
            timestamp: "2026-12-18T14:00:00Z".into(),
            anon_id: "anon-1".into(),
            user_id: "u1".into(),
            ..Default::default()
        }],
        sent_time: Some("2026-12-18T14:00:01Z".into()),
        consent: Some(AnalyticsConsent::AnalyticsConsentGranted),
    })
    .await
    .unwrap();

    let crash = CrashReport {
        event_time: "2026-12-18T14:00:00Z".into(),
        exception_type: "Panic".into(),
        message: "index out of bounds".into(),
        service_name: "keel-game".into(),
        release: "1.4.0".into(),
        stack_frames: vec![CrashStackFrame {
            function: "render_frame".into(),
            file: "src/render.rs".into(),
            line: Some(42),
            column: Some(9),
        }],
        breadcrumbs: vec![],
    };
    mock(
        "/v1/orgs/o/projects/p/envs/e/error_groups:capture",
        json!({
            "error_event": {
                "event_time": "2026-12-18T14:00:00Z",
                "exception_type": "Panic",
                "message": "index out of bounds",
                "service_name": "keel-game",
                "release": "1.4.0",
                "stack_frames": [{"function":"render_frame","file":"src/render.rs","line":42,"column":9}]
            }
        }),
        json!({"sample_rate": 1.0}),
    )
    .capture_report(&crash)
    .await
    .unwrap();

    let schema =
        json!({"type":"object","properties":{"move":{"type":"string"}},"required":["move"]});
    let gen_svc = mock(
        "/v1/chat/completions",
        json!({
            "model": "openai/gpt-6.3-astra",
            "messages": [
                {"role": "system", "content": "Be brief"},
                {"role": "user", "content": "Next move?"}
            ],
            "max_completion_tokens": 128,
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "move_reply",
                    "schema": schema,
                    "strict": true
                }
            }
        }),
        json!({
            "model": "openai/gpt-6.3-astra",
            "choices": [{
                "finish_reason": "stop",
                "message": {"content": "{\"move\":\"e4\"}"}
            }],
            "usage": {
                "prompt_tokens": 120,
                "prompt_tokens_details": {"cached_tokens": 80},
                "completion_tokens": 12,
                "total_tokens": 132
            }
        }),
    );
    let gen_resp = gen_svc
        .generate(
            &GenerateRequest::new(
                "openai/gpt-6.3-astra",
                vec![
                    ChatMessage::system("Be brief"),
                    ChatMessage::user("Next move?"),
                ],
            )
            .with_max_completion_tokens(128)
            .with_response_format(ResponseFormat::JsonSchema {
                name: "move_reply".into(),
                schema,
                strict: true,
            }),
        )
        .await
        .unwrap();
    assert_eq!(gen_resp.text, "{\"move\":\"e4\"}");
    assert_eq!(gen_resp.finish_reason.as_deref(), Some("stop"));
    assert_eq!(
        gen_resp.usage,
        TokenUsage {
            input_tokens: 120,
            cached_input_tokens: 80,
            output_tokens: 12,
            total_tokens: 132,
        }
    );
}
