use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine as _};
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use sylphx::auth::verify::Jwk;
use sylphx::{Client, Error, HttpRequest, HttpResponse, Transport};
use sylphx_keel::ports::*;
use sylphx_keel::*;

const ENV: &str = "orgs/o/projects/p/envs/e";
const INSTALL_USER: &str = "inst_01234567-89ab-cdef-0123-456789abcdef";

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

fn keys() -> KeySet {
    KeySet {
        keys: vec![jwk("old", 1), jwk("new", 7)],
    }
}

fn sign(claims: Value, seed: u8) -> String {
    let head = json!({"alg":"EdDSA","kid":"new","typ":"money-grant+jwt"});
    let input = format!(
        "{}.{}",
        B64.encode(head.to_string()),
        B64.encode(claims.to_string())
    );
    let sig = SigningKey::from_bytes(&[seed; 32]).sign(input.as_bytes());
    format!("{input}.{}", B64.encode(sig.to_bytes()))
}

fn purchase() -> Purchase<'static> {
    Purchase {
        user_id: "u1",
        product_id: "annual",
        store: Store::AppStore,
        bundle_or_package: "app",
    }
}

fn claims() -> Value {
    json!({
        "iss": "https://api.sylphx.com/v1/money",
        "aud": "sylphx:env:e",
        "iat": 90,
        "exp": 110,
        "sub": "u1",
        "product_id": "annual",
        "product": "pro_annual",
        "store_purchase": "orgs/o/projects/p/envs/e/store_purchases/sp_1",
        "transaction_id": "123",
        "original_transaction_id": "100",
        "platform": "ios",
        "bundle_or_package": "app",
        "quantity": 1,
        "environment": "production",
        "grants": {"gems": "500"}
    })
}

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

#[test]
fn verified_grant_typed_accessors_and_entitlement_access_rules() {
    let grant = verifier()
        .verify(&sign(claims(), 7), purchase(), 100)
        .unwrap();
    assert_eq!(grant.subject(), "u1");
    assert_eq!(grant.product_id(), "annual");
    assert_eq!(grant.product_key(), Some("pro_annual"));
    assert_eq!(
        grant.store_purchase(),
        Some("orgs/o/projects/p/envs/e/store_purchases/sp_1")
    );
    assert_eq!(grant.platform(), Store::AppStore);
    assert_eq!(grant.bundle_or_package(), "app");
    assert_eq!(grant.transaction_id(), "123");
    assert_eq!(grant.original_transaction_id(), Some("100"));
    assert_eq!(grant.quantity(), 1);
    assert_eq!(grant.environment(), GrantEnvironment::Production);
    assert_eq!(grant.issued_at(), 90);
    assert_eq!(grant.expires_at(), 110);
    assert_eq!(grant.grants().get("gems").map(String::as_str), Some("500"));
    assert!(grant.has_access_at(105));
    assert!(!grant.has_access_at(110));

    let mut sub_claims = claims();
    sub_claims["subscription"] = json!({
        "expires_at": 1000,
        "auto_renew": true,
        "revoked": false,
        "revision": 3
    });
    let sub_grant = verifier()
        .verify(&sign(sub_claims, 7), purchase(), 100)
        .unwrap();
    assert_eq!(
        sub_grant.subscription(),
        Some(SubscriptionSnapshot {
            expires_at: 1000,
            auto_renew: true,
            revoked: false,
            revision: 3,
        })
    );
    assert!(sub_grant.has_access_at(999));
    assert!(!sub_grant.has_access_at(1000));

    let mut revoked_sub = claims();
    revoked_sub["subscription"] = json!({
        "expires_at": 1000,
        "auto_renew": false,
        "revoked": true,
        "revision": 4
    });
    assert!(!verifier()
        .verify(&sign(revoked_sub, 7), purchase(), 100)
        .unwrap()
        .has_access_at(100));

    let mut nc_claims = claims();
    nc_claims["non_consumable"] = json!({"revoked": false, "revision": 2});
    assert!(verifier()
        .verify(&sign(nc_claims, 7), purchase(), 100)
        .unwrap()
        .has_access_at(999_999));

    let mut nc_revoked = claims();
    nc_revoked["non_consumable"] = json!({"revoked": true, "revision": 3});
    assert!(!verifier()
        .verify(&sign(nc_revoked, 7), purchase(), 100)
        .unwrap()
        .has_access_at(100));

    let mut bad_sub = claims();
    bad_sub["subscription"] = json!({"expires_at": "not-a-number"});
    assert!(verifier()
        .verify(&sign(bad_sub, 7), purchase(), 100)
        .is_err());

    let token = sign(claims(), 7);
    assert!(verifier().verify(&token, purchase(), 112).is_err());
    assert!(verifier()
        .with_leeway(Duration::from_secs(5))
        .verify(&token, purchase(), 112)
        .is_ok());
}

#[test]
fn oidc_endpoints_and_auth_helpers() {
    let auth = Auth::for_issuer(keys(), "https://issuer.example/", "game");
    let t = sign(
        json!({"iss":"https://issuer.example","aud":"game","sub":"player","exp":110}),
        7,
    );
    assert_eq!(auth.subject(&t, 100).unwrap(), "player");
    assert_eq!(
        auth.verify_claims(&t, 100).unwrap().subject(),
        Some("player")
    );

    let oidc = OidcEndpoints::for_issuer("https://api.sylphx.com/");
    assert_eq!(oidc.issuer, "https://api.sylphx.com");
    assert_eq!(
        oidc.authorization_endpoint,
        "https://api.sylphx.com/v1/oauth/authorize"
    );
    assert_eq!(oidc.token_endpoint, "https://api.sylphx.com/v1/oauth/token");
    assert_eq!(oidc.jwks_uri, "https://api.sylphx.com/v1/oauth/jwks.json");
    assert_eq!(
        oidc.userinfo_endpoint,
        "https://api.sylphx.com/v1/oauth/userinfo"
    );
    assert_eq!(
        oidc.revocation_endpoint,
        "https://api.sylphx.com/v1/oauth/revoke"
    );
    assert_eq!(
        oidc.pushed_authorization_request_endpoint,
        "https://api.sylphx.com/v1/oauth/par"
    );
}

#[tokio::test]
async fn client_door_and_detailed_validation() {
    let server_path = "/v1/orgs/o/projects/p/envs/e/store_purchases:verify";
    let detailed = mock(
        server_path,
        json!({"subject":{"end_user":"u1"},"store":"app_store","signed_transaction":"tx"}),
        json!({"grant_token":"signed","already_verified":true}),
    )
    .validate_detailed(purchase(), "tx", None)
    .await
    .unwrap();
    assert_eq!(detailed.grant_token, "signed");
    assert!(detailed.already_verified);

    let client_path = "/v1/orgs/o/projects/p/envs/e/store_purchases:clientVerify";
    let play_install = Purchase {
        user_id: INSTALL_USER,
        store: Store::GooglePlay,
        ..purchase()
    };
    let expected_body = json!({
        "subject": {"end_user": INSTALL_USER},
        "store": "google_play",
        "purchase_token": "play-tok",
        "product_id": "annual",
        "package_name": "app",
        "account_token": "acct-sha256"
    });
    let svc = mock(
        client_path,
        expected_body,
        json!({"grant_token":"signed","store_completion":"acknowledged"}),
    )
    .with_client_door();
    assert_eq!(svc.verify_door(), VerifyDoor::Client);
    let out = svc
        .validate_detailed(play_install, "play-native:play-tok", Some("acct-sha256"))
        .await
        .unwrap();
    assert_eq!(out.grant_token, "signed");
    assert_eq!(out.store_completion, "acknowledged");

    let bad_subject = mock(client_path, Value::Null, json!({})).with_client_door();
    assert!(bad_subject
        .validate(
            Purchase {
                store: Store::GooglePlay,
                ..purchase()
            },
            "play-tok"
        )
        .await
        .is_err());
    let bad_store = mock(client_path, Value::Null, json!({})).with_client_door();
    assert!(bad_store
        .validate(
            Purchase {
                user_id: INSTALL_USER,
                store: Store::AppStore,
                ..purchase()
            },
            "jws"
        )
        .await
        .is_err());
}
