use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};
use sylphx::{Client, Error, HttpRequest, HttpResponse, Transport};
use sylphx_keel::{ports::*, *};

fn keys() -> KeySet {
    let key = SigningKey::from_bytes(&[7; 32]);
    serde_json::from_value(json!({"keys":[{"kty":"OKP","crv":"Ed25519","kid":"new","x":B64.encode(key.verifying_key().as_bytes())}]})).unwrap()
}
fn sign(payload: Value, seed: u8) -> String {
    let header = json!({"alg":"EdDSA","kid":"new","typ":"money-grant+jwt"});
    let input = format!(
        "{}.{}",
        B64.encode(header.to_string()),
        B64.encode(payload.to_string())
    );
    let sig = SigningKey::from_bytes(&[seed; 32]).sign(input.as_bytes());
    format!("{input}.{}", B64.encode(sig.to_bytes()))
}
fn purchase() -> Purchase<'static> {
    Purchase {
        user_id: "u1",
        store: Store::AppStore,
        product_id: "annual",
        bundle_or_package: "app",
    }
}
fn claims() -> Value {
    json!({"iss":"https://api.sylphx.com/v1/money","aud":"sylphx:env:e","iat":90,"exp":110,"sub":"u1","product_id":"annual","transaction_id":"123","platform":"ios","bundle_or_package":"app","quantity":1,"environment":"production"})
}
fn verifier() -> GrantVerifier {
    GrantVerifier::new(keys(), "e", vec!["monthly".into(), "annual".into()])
}
#[test]
fn allows_each_sku_only_for_matching_purchase() {
    for id in ["monthly", "annual", "other"] {
        let mut c = claims();
        c["product_id"] = json!(id);
        let token = sign(c, 7);
        let p = Purchase {
            product_id: id,
            ..purchase()
        };
        assert_eq!(verifier().verify(&token, p, 100).is_ok(), id != "other");
        assert_eq!(
            verifier().verify(&token, purchase(), 100).is_ok(),
            id == "annual"
        );
    }
}
#[test]
fn rejects_wrong_signer_and_signed_invalid_claims() {
    assert!(verifier()
        .verify(&sign(claims(), 8), purchase(), 100)
        .is_err());
    for (field, value) in [
        ("exp", json!(100)),
        ("iat", json!(101)),
        ("iat", json!(u64::MAX)),
        ("iat", json!(-1)),
        ("sub", json!("other")),
        ("platform", json!("android")),
        ("bundle_or_package", json!("other")),
        ("transaction_id", json!("")),
        ("quantity", json!(0)),
        ("iss", json!("other")),
        ("aud", json!("other")),
        ("environment", json!("sandbox")),
    ] {
        let mut c = claims();
        c[field] = value;
        let token = sign(c, 7);
        assert!(
            verifier().verify(&token, purchase(), 100).is_err(),
            "{field}"
        );
        if field == "environment" {
            assert!(verifier()
                .allow_sandbox_for_tests()
                .verify(&token, purchase(), 100)
                .is_ok());
        }
    }
}
#[test]
fn verifies_auth_subject_and_audience() {
    let mut expect = Expect::issuer("https://issuer.example");
    expect.audiences.push("game".into());
    let auth = Auth {
        keys: keys(),
        expect,
    };
    let t = sign(
        json!({"iss":"https://issuer.example","aud":"game","sub":"player","exp":110}),
        7,
    );
    assert_eq!(auth.subject(&t, 100).unwrap(), "player");
    for (aud, sub) in [("other", "player"), ("game", "  ")] {
        let token = sign(
            json!({"iss":"https://issuer.example","aud":aud,"sub":sub,"exp":110}),
            7,
        );
        assert!(auth.subject(&token, 100).is_err());
    }
}
const ENV: &str = "orgs/o/projects/p/envs/e";
struct Mock(&'static str, Value, Value, u16);
impl Transport for Mock {
    async fn send(&self, r: HttpRequest) -> Result<HttpResponse, Error> {
        assert_eq!(r.path, self.0);
        assert_eq!(r.method, if self.1.is_null() { "GET" } else { "POST" });
        assert_eq!(r.body.unwrap_or_default(), self.1);
        Ok(HttpResponse {
            status: self.3,
            body: self.2.to_string().into_bytes(),
            request_id: None,
        })
    }
}
fn mock(path: &'static str, body: Value, response: Value) -> Services<Mock> {
    Services::new(Client::new(Mock(path, body, response, 200)), ENV.into())
}
#[tokio::test]
async fn receipt_wire_formats_and_fail_closed_decode() {
    let path = "/v1/orgs/o/projects/p/envs/e/store_purchases:verify";
    let apple = json!({"subject":{"end_user":"u1"},"store":"app_store","signed_transaction":"tx"});
    let play = json!({"subject":{"end_user":"u1"},"store":"google_play","purchase_token":"tx","product_id":"annual","package_name":"app"});
    for (store, body) in [(Store::AppStore, apple), (Store::GooglePlay, play)] {
        let p = Purchase {
            store,
            ..purchase()
        };
        assert_eq!(
            mock(path, body.clone(), json!({"grant_token":"signed"}))
                .validate(p, "tx")
                .await
                .unwrap(),
            "signed"
        );
        assert!(mock(path, body.clone(), json!({}))
            .validate(p, "tx")
            .await
            .is_err());
        let denied = Services::new(
            Client::new(Mock(path, body, json!({"grant_token":"signed"}), 403)),
            ENV.into(),
        );
        assert!(denied.validate(p, "tx").await.is_err());
    }
}
#[tokio::test]
async fn service_routes_and_bodies() {
    let usage = json!({"quantity":"1"});
    mock(
        "/v1/orgs/o/projects/p/envs/e/usage_events",
        usage.clone(),
        json!({}),
    )
    .record(usage)
    .await
    .unwrap();
    mock(
        "/v1/orgs/o/projects/p/envs/e/config_flags:evaluate",
        json!({"context":{"user_id":"u"},"config_flags":["a"]}),
        json!({"evaluations":[]}),
    )
    .evaluate(&["a"], json!({"user_id":"u"}))
    .await
    .unwrap();
    mock(
        "/v1/orgs/o/projects/p/envs/e/config_flags:snapshot",
        Value::Null,
        json!({}),
    )
    .snapshot()
    .await
    .unwrap();
    let event = json!({"name":"open"});
    mock(
        "/v1/orgs/o/projects/p/envs/e/analytics_events:batch",
        json!({"events":[event]}),
        json!({}),
    )
    .emit(&[event])
    .await
    .unwrap();
    let ai = mock(
        "/v1/chat/completions",
        json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
        json!({"choices":[{"message":{"content":"hello"}}]}),
    );
    assert_eq!(ai.complete("m", "hi").await.unwrap(), "hello");
}

#[tokio::test]
async fn keel_wire_store_names_and_prefixed_receipts_align_with_grant_contract() {
    for (store, wire) in [
        (Store::AppStore, "ios"),
        (Store::GooglePlay, "android"),
        (Store::Web, "web"),
        (Store::Desktop, "desktop"),
    ] {
        assert_eq!(store.wire_name(), wire);
        assert_eq!(Store::from_wire(wire), Some(store));
    }
    assert_eq!(Store::from_wire("unknown"), None);

    // Web & Desktop grants verify offline with their `GRANT_CONTRACT.md` platform claim.
    for store in [Store::Web, Store::Desktop] {
        let mut c = claims();
        c["platform"] = json!(store.wire_name());
        let p = Purchase {
            store,
            ..purchase()
        };
        assert!(verifier().verify(&sign(c, 7), p, 100).is_ok());
    }

    // Custom issuer + typ mirror `keel_commerce::grant::GrantPolicy`.
    let custom_header = json!({"alg":"EdDSA","kid":"new","typ":"custom-grant+jwt"});
    let mut custom_claims = claims();
    custom_claims["iss"] = json!("https://staging.sylphx.com/v1/money");
    let input = format!(
        "{}.{}",
        B64.encode(custom_header.to_string()),
        B64.encode(custom_claims.to_string())
    );
    let sig = SigningKey::from_bytes(&[7; 32]).sign(input.as_bytes());
    let custom_token = format!("{input}.{}", B64.encode(sig.to_bytes()));
    let custom_v = verifier()
        .with_issuer("https://staging.sylphx.com/v1/money")
        .with_typ("custom-grant+jwt");
    assert!(custom_v.verify(&custom_token, purchase(), 100).is_ok());

    // `storekit-native:` and `play-native:` prefixes from `keel_commerce` normalize cleanly.
    let path = "/v1/orgs/o/projects/p/envs/e/store_purchases:verify";
    let apple_body =
        json!({"subject":{"end_user":"u1"},"store":"app_store","signed_transaction":"jws-payload"});
    assert_eq!(
        mock(path, apple_body, json!({"grant_token":"signed"}))
            .validate(purchase(), "storekit-native:jws-payload")
            .await
            .unwrap(),
        "signed"
    );
    let play_body = json!({"subject":{"end_user":"u1"},"store":"google_play","purchase_token":"play-tok","product_id":"annual","package_name":"app"});
    let play_p = Purchase {
        store: Store::GooglePlay,
        ..purchase()
    };
    assert_eq!(
        mock(path, play_body, json!({"grant_token":"signed"}))
            .validate(play_p, "play-native:play-tok")
            .await
            .unwrap(),
        "signed"
    );
    assert!(mock(path, Value::Null, json!({}))
        .validate(purchase(), "storekit-native:")
        .await
        .is_err());
}

#[tokio::test]
async fn rejects_incompatible_receipts_before_transport() {
    let services = mock("must not send", Value::Null, Value::Null);
    for (store, receipt) in [
        (Store::AppStore, "play-native:token"),
        (Store::GooglePlay, "storekit-native:jws"),
        (Store::GooglePlay, "play-native:  "),
        (Store::Web, "token"),
        (Store::Desktop, "token"),
    ] {
        let p = Purchase {
            store,
            ..purchase()
        };
        assert!(matches!(
            services.validate(p, receipt).await,
            Err(Error::InvalidArgument(_))
        ));
    }
}

#[tokio::test]
async fn rejects_missing_or_blank_ai_text() {
    for response in [
        json!({"choices":[]}),
        json!({"choices":[{"message":{"content":"  "}}]}),
    ] {
        let ai = mock(
            "/v1/chat/completions",
            json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
            response,
        );
        assert!(matches!(
            ai.complete("m", "hi").await,
            Err(Error::InvalidArgument(_))
        ));
    }
}
#[test]
fn oidc_binds_login_to_nonce_and_client() {
    let auth = Auth {
        keys: keys(),
        expect: Expect::issuer("https://issuer.example").audience("game"),
    };
    let claims = json!({"iss":"https://issuer.example","aud":"game","sub":"player","exp":110,"iat":90,"nonce":"challenge"});
    let token = sign(claims.clone(), 7);
    assert_eq!(auth.id_subject(&token, "challenge", 100).unwrap(), "player");
    assert!(auth.id_subject(&token, "different", 100).is_err());
    for (field, value) in [
        ("azp", json!("other")),
        ("aud", json!(["game", "other"])),
        ("iat", Value::Null),
        ("nonce", Value::Null),
    ] {
        let mut bad = claims.clone();
        bad[field] = value;
        assert!(auth.id_subject(&sign(bad, 7), "challenge", 100).is_err());
    }
}
#[tokio::test]
async fn access_requires_consistent_platform_decision() {
    let service = |response| {
        mock(
            "/v1/orgs/o/projects/p/envs/e/entitlement_grants:check",
            json!({"subject":{"end_user":"player"},"feature":"premium"}),
            response,
        )
    };
    for (decision, entitled) in [("entitled", true), ("not_entitled", false)] {
        assert_eq!(
            service(json!({"decision":decision,"entitled":entitled}))
                .entitled("player", "premium")
                .await
                .unwrap(),
            entitled
        );
    }
    assert!(service(json!({"decision":"not_entitled","entitled":true}))
        .entitled("player", "premium")
        .await
        .is_err());
}
