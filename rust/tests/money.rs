//! Money's app-facing contract: discover the key's environment, read prices,
//! create hosted checkout, and check an end-user entitlement.
use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;

use serde_json::{json, Value};
use sylphx::{money, Client, Error, HttpRequest, HttpResponse, Transport};

const ENV: &str = "orgs/o/projects/p/envs/e";

#[derive(Default)]
struct Recorder {
    requests: Mutex<Vec<HttpRequest>>,
    replies: Mutex<VecDeque<Vec<u8>>>,
}

impl Recorder {
    fn replies(values: impl IntoIterator<Item = Value>) -> Self {
        Self {
            replies: Mutex::new(
                values
                    .into_iter()
                    .map(|v| serde_json::to_vec(&v).unwrap())
                    .collect(),
            ),
            ..Self::default()
        }
    }
}

impl Transport for Recorder {
    fn send(
        &self,
        request: HttpRequest,
    ) -> impl Future<Output = Result<HttpResponse, Error>> + Send {
        self.requests.lock().unwrap().push(request);
        let body = self.replies.lock().unwrap().pop_front().unwrap();
        async move {
            Ok(HttpResponse {
                status: 200,
                request_id: None,
                body,
            })
        }
    }
}

fn ready<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    match future.as_mut().poll(&mut cx) {
        std::task::Poll::Ready(value) => value,
        std::task::Poll::Pending => panic!("recording transport must be ready"),
    }
}

#[test]
fn catalogue_uses_the_environment_discovered_by_whoami() {
    let client = Client::new(Recorder::replies([
        json!({"env": ENV}),
        json!({"spec": {"products": [{"key": "plan", "prices": [{"key": "monthly", "unit_amounts": {"USD": "1100"}}]}]}}),
    ]));
    let me = ready(client.access().whoami(Default::default())).unwrap();
    let request: money::GetCatalogRequest = serde_json::from_value(json!({
        "name": format!("{}/price_catalogs/default", me.env)
    }))
    .unwrap();
    let catalog = ready(client.money().price_catalogs().get(request)).unwrap();
    let products = catalog.spec.unwrap().products;
    assert_eq!(products[0].prices[0].unit_amounts["USD"], "1100");
    let requests = client.transport().requests.lock().unwrap();
    assert_eq!(requests[0].path, "/v1/whoami");
    assert_eq!(
        requests[1].path,
        format!("/v1/{ENV}/price_catalogs/default")
    );
    assert_eq!(requests[1].method, "GET");
    assert!(!requests[1].mutation);
}

#[test]
fn checkout_typed_and_dynamic_calls_send_only_the_session_body() {
    let client = Client::new(Recorder::replies([
        json!({"url": "https://checkout.example/session"}),
        json!({"url": "https://checkout.example/session"}),
    ]));
    let session = json!({
        "subject": {"end_user": "learner"},
        "line_items": [{"price": "monthly", "quantity": 1}],
        "success_url": "https://app.example/billing/return",
        "cancel_url": "https://app.example/pricing",
        "currency_code": "USD",
        "metadata": {"consent_id": "consent-1"}
    });
    let args = json!({"parent": ENV, "checkout_session": session});
    let request: money::CreateCheckoutSessionRequest =
        serde_json::from_value(args.clone()).unwrap();
    let result = ready(client.money().checkout_sessions().create(request)).unwrap();
    assert_eq!(result.url, "https://checkout.example/session");
    ready(client.invoke("money.checkout_sessions.create", args)).unwrap();
    let requests = client.transport().requests.lock().unwrap();
    assert_eq!(requests[0], requests[1]);
    assert_eq!(requests[0].path, format!("/v1/{ENV}/checkout_sessions"));
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].body, Some(session));
    assert!(
        requests[0].mutation,
        "SDK transport must attach mutation idempotency"
    );
}

#[test]
fn entitlement_check_preserves_subject_feature_limit_and_expiry() {
    let client = Client::new(Recorder::replies([
        json!({"decision": "entitled", "entitled": true, "limit": "50", "expire_time": "2030-01-01T00:00:00Z"}),
        json!({"decision": "not_entitled"}),
        json!({"decision": "not_entitled", "entitled": false}),
    ]));
    let args = json!({"parent": ENV, "subject": {"end_user": "learner"}, "feature": "pro"});
    let request: money::CheckEntitlementRequest = serde_json::from_value(args.clone()).unwrap();
    let grant = ready(client.money().entitlement_grants().check(request)).unwrap();
    assert!(grant.entitled);
    assert_eq!(grant.decision, Some(money::EntitlementDecision::Entitled));
    assert_eq!(grant.limit, "50");
    assert_eq!(grant.expire_time, "2030-01-01T00:00:00Z");
    let request: money::CheckEntitlementRequest = serde_json::from_value(args.clone()).unwrap();
    let denied = ready(client.money().entitlement_grants().check(request)).unwrap();
    assert!(!denied.entitled);
    assert_eq!(
        denied.decision,
        Some(money::EntitlementDecision::NotEntitled)
    );
    let dynamic = ready(client.invoke("money.entitlement_grants.check", args)).unwrap();
    assert_eq!(
        dynamic,
        json!({"decision": "not_entitled", "entitled": false})
    );
    let requests = client.transport().requests.lock().unwrap();
    assert_eq!(
        requests[0].path,
        format!("/v1/{ENV}/entitlement_grants:check")
    );
    assert_eq!(
        requests[0].body,
        Some(json!({"subject": {"end_user": "learner"}, "feature": "pro"}))
    );
    // The HTTP runtime marks POSTs for idempotency even when the contract
    // effect is read; the request still needs only billing:read.
    assert!(requests[0].mutation);
}

#[test]
fn a_key_without_an_environment_cannot_call_money() {
    let client = Client::new(Recorder::replies([json!({"org": "orgs/o"})]));
    let me = ready(client.access().whoami(Default::default())).unwrap();
    let result = ready(client.invoke(
        "money.price_catalogs.get",
        json!({
            "name": format!("{}/price_catalogs/default", me.env)
        }),
    ));
    assert!(matches!(result, Err(Error::InvalidArgument(_))));
    assert_eq!(client.transport().requests.lock().unwrap().len(), 1);
}

#[test]
fn entitlement_check_refuses_success_bodies_without_a_coherent_decision() {
    let args = json!({"parent": ENV, "subject": {"end_user": "learner"}, "feature": "pro"});
    for body in [
        &b""[..],
        b" \n",
        b"{}",
        b"{",
        b"null",
        br#"[true,"","","","","entitled"]"#,
        br#"{"entitled":true}"#,
        br#"{"entitled":false}"#,
        br#"{"decision":"unspecified"}"#,
        br#"{"decision":"future_decision"}"#,
        br#"{"decision":null}"#,
        br#"{"decision":2}"#,
        br#"{"decision":"entitled"}"#,
        br#"{"decision":"entitled","entitled":false}"#,
        br#"{"decision":"not_entitled","entitled":true}"#,
        br#"{"decision":"not_entitled","entitled":"false"}"#,
        br#"{"decision":"not_entitled","decision":"not_entitled"}"#,
        br#"{"decision":"not_entitled","limit":50}"#,
    ] {
        let client = Client::new(Recorder {
            replies: Mutex::new([body.to_vec(), body.to_vec()].into()),
            ..Recorder::default()
        });
        let request: money::CheckEntitlementRequest = serde_json::from_value(args.clone()).unwrap();
        assert!(
            matches!(
                ready(client.money().entitlement_grants().check(request)),
                Err(Error::Decode(_))
            ),
            "typed check accepted {body:?}",
        );
        assert!(
            matches!(
                ready(client.invoke("money.entitlement_grants.check", args.clone())),
                Err(Error::Decode(_))
            ),
            "dynamic check accepted {body:?}",
        );
    }
}

#[test]
fn entitlement_batch_validates_cardinality_decision_and_parent() {
    let args =
        json!({"parent": ENV, "subject": {"end_user": "learner"}, "features": ["pro", "pro"]});
    let grant = json!({"decision":"entitled", "entitled":true, "entitlement_grant":format!("{ENV}/entitlement_grants/eg-1")});
    let denied = json!({"decision":"not_entitled"});
    let good = json!({"results": [grant.clone(), denied.clone()]});
    let foreign = json!({"decision":"entitled","entitled":true,"entitlementGrant":"orgs/o/projects/p/envs/elsewhere/entitlement_grants/eg-1"});
    for (body, valid) in [
        (good, true),
        (json!({"results": [grant.clone()]}), false),
        (
            json!({"results": [grant.clone(), denied.clone(), denied.clone()]}),
            false,
        ),
        (
            json!({"results": [grant, {"decision":"not_entitled","entitled":true}]}),
            false,
        ),
        (json!({"results": [foreign, denied]}), false),
    ] {
        let client = Client::new(Recorder::replies([body.clone(), body]));
        let request = serde_json::from_value(args.clone()).unwrap();
        let typed = ready(client.money().entitlement_grants().batch_check(request));
        let dynamic = ready(client.invoke("money.entitlement_grants.batch_check", args.clone()));
        if valid {
            assert_eq!(typed.unwrap().results.len(), 2);
            assert_eq!(dynamic.unwrap()["results"].as_array().unwrap().len(), 2);
        } else {
            assert!(matches!(typed, Err(Error::Decode(_))), "{typed:?}");
            assert!(matches!(dynamic, Err(Error::Decode(_))), "{dynamic:?}");
        }
    }
}

#[test]
fn storefront_catalog_checkout_claim_redeem_portal_and_entitlement_match_live_wire() {
    let client = Client::new(Recorder::replies([
        json!({
            "name": format!("{ENV}/price_catalogs/default"),
            "uid": "cat_fs01abc",
            "spec": {"currency_mode": "country_locked", "products": [{"key": "pro", "prices": [{"key": "pro_monthly", "unit_amounts": {"USD": "1999", "GBP": "1599"}}]}]},
            "products": [{"key": "pro", "prices": [{"key": "pro_monthly", "unit_amounts": {"USD": "1999", "GBP": "1599"}}]}]
        }),
        json!({
            "name": format!("{ENV}/checkout_sessions/chk_123"),
            "url": "https://checkout.stripe.test/guest",
            "guest": true,
            "claimed": false,
            "claim_secret": "clm_test_123"
        }),
        json!({"url": "https://checkout.stripe.test/user", "state": "open"}),
        json!({
            "name": format!("{ENV}/checkout_sessions/chk_123"),
            "guest": true,
            "claimed": true,
            "claimed_by": "usr_123",
            "claim_method": "claim_secret",
            "idempotent_replay": true
        }),
        json!({
            "name": format!("{ENV}/checkout_sessions/chk_123"),
            "guest": true,
            "claimed": true,
            "claimed_by": "usr_123"
        }),
        json!({
            "checkout_session": format!("{ENV}/checkout_sessions/chk_123"),
            "mode": "payment",
            "paid": true,
            "payment_status": "paid",
            "transaction_id": "pi_test_123",
            "amount_total": 4900,
            "amount_subtotal": "4900",
            "currency_code": "USD",
            "grant_token": "eyJ.grant.sig",
            "licence_tokens": [{"line": 0, "token": "eyJ.lic.sig"}],
            "invoice_pdf_url": "/v1/money/checkout_sessions/cs_test_123/invoice.pdf?token=inv_1"
        }),
        json!({"url": "https://billing.stripe.test/portal_1"}),
        json!({"subject_id": "usr_123", "entitled": true, "limit": "250"}),
    ]));

    let catalog = ready(client.money().storefront().get_catalog(
        serde_json::from_value(json!({"org": "o", "project": "p", "env": "e"})).unwrap(),
    ))
    .unwrap();
    assert_eq!(catalog.products[0].prices[0].unit_amounts["GBP"], "1599");

    let guest = ready(
        client.money().storefront().create_checkout(
            serde_json::from_value(json!({
                "org": "o",
                "project": "p",
                "env": "e",
                "price": "pro_monthly",
                "quantity": 1,
                "success_url": "https://store.example/return?session_id={CHECKOUT_SESSION_ID}",
                "consent": {"terms_accepted": true, "terms_version": "v1", "terms_text": "Agreed"}
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert_eq!(guest.guest, Some(true));
    assert_eq!(guest.claimed, Some(false));
    assert_eq!(guest.claim_secret, "clm_test_123");

    let user_co = ready(
        client.money().storefront().create_user_checkout(
            serde_json::from_value(json!({
                "org": "o",
                "project": "p",
                "env": "e",
                "subject": {"end_user": "usr_123"},
                "line_items": [{"price": "pro_monthly", "quantity": 1}],
                "success_url": "https://app.example/done?session_id={CHECKOUT_SESSION_ID}"
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert_eq!(user_co.url, "https://checkout.stripe.test/user");

    let client_claimed = ready(
        client.money().storefront().claim_checkout(
            serde_json::from_value(json!({
                "org": "o",
                "project": "p",
                "env": "e",
                "checkout_session": "cs_test_123",
                "claim_secret": "clm_test_123"
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert_eq!(client_claimed.claimed, Some(true));
    assert_eq!(client_claimed.idempotent_replay, Some(true));

    let server_claimed = ready(
        client.money().checkout_sessions().claim(
            serde_json::from_value(json!({
                "name": format!("{ENV}/checkout_sessions/cs_test_123"),
                "claim_secret": "clm_test_123",
                "subject": {"end_user": "usr_123"}
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert_eq!(server_claimed.claimed_by, "usr_123");

    let redeemed = ready(
        client.money().storefront().redeem_checkout(
            serde_json::from_value(json!({
                "checkout_session": "cs_test_123",
                "claim_secret": "clm_test_123"
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert!(redeemed.paid);
    assert_eq!(redeemed.amount_total, Some(4900));
    assert_eq!(redeemed.amount_subtotal, Some(4900));
    assert_eq!(redeemed.licence_tokens.len(), 1);
    assert_eq!(redeemed.licence_tokens[0].token, "eyJ.lic.sig");

    let portal = ready(
        client.money().storefront().create_user_portal(
            serde_json::from_value(json!({
                "org": "o",
                "project": "p",
                "env": "e",
                "subject": {"end_user": "usr_123"},
                "return_url": "https://app.example/billing"
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert_eq!(portal.url, "https://billing.stripe.test/portal_1");

    let mine = ready(
        client.money().storefront().get_my_entitlement(
            serde_json::from_value(json!({
                "org": "o",
                "project": "p",
                "env": "e",
                "feature": "pro.exports",
                "customer_organization": "org_cust_1"
            }))
            .unwrap(),
        ),
    )
    .unwrap();
    assert!(mine.entitled);
    assert_eq!(mine.limit, "250");

    let requests = client.transport().requests.lock().unwrap();
    assert_eq!(requests[0].path, format!("/v1/money/{ENV}/catalog"));
    assert_eq!(requests[0].origin, Some("https://api.sylphx.com"));
    assert_eq!(
        requests[1].path,
        format!("/v1/money/{ENV}/checkout_sessions:clientCreate")
    );
    assert_eq!(requests[1].body.as_ref().unwrap().get("org"), None);
    assert_eq!(
        requests[2].path,
        format!("/v1/money/{ENV}/checkout_sessions:userCreate")
    );
    assert_eq!(
        requests[3].path,
        format!("/v1/money/{ENV}/checkout_sessions/cs_test_123:claim")
    );
    assert_eq!(
        requests[3].body,
        Some(json!({"claim_secret": "clm_test_123"}))
    );
    assert_eq!(
        requests[4].path,
        format!("/v1/{ENV}/checkout_sessions/cs_test_123:claim")
    );
    assert_eq!(requests[4].origin, None);
    assert_eq!(requests[5].path, "/v1/money/checkout_sessions:redeem");
    assert_eq!(
        requests[6].path,
        format!("/v1/money/{ENV}/portal_sessions:userCreate")
    );
    assert_eq!(
        requests[7].path,
        format!("/v1/money/{ENV}/entitlement_grants:getMine")
    );
    assert_eq!(
        requests[7].query,
        vec![
            ("feature".into(), "pro.exports".into()),
            ("customer_organization".into(), "org_cust_1".into()),
        ]
    );
}

#[cfg(feature = "webhooks")]
#[test]
fn events_webhooks_cross_sdk_parity_with_typescript() {
    use sylphx::events::webhooks::{
        sign_webhook, verify_webhook, VerifyWebhookOptions, WebhookHeaderValues,
        WebhookVerifyErrorCode,
    };

    // Shared cross-SDK vector A: UTF-8 CloudEvent payload (matches clients/typescript/test/events-webhooks.test.ts)
    let utf8_secret = "whsec_c3lscGh4X3Rlc3Rfd2ViaG9va19zZWNyZXRfMzJi"; // gitleaks:allow
    let utf8_id = "msg_01m9money_settled_utf8"; // gitleaks:allow
    let utf8_ts = 1_765_195_200_i64;
    let utf8_body = r#"{"id":"evt_01m9test","type":"money.checkout.settled","data":{"amount":"1999","label":"Pro — 專業版"}}"#;
    let utf8_sig = "v1,njOWiWVFZGqxh6QXw2RyO+Az73lZpmiCZIks7lB3Bxk=";
    assert_eq!(
        sign_webhook(utf8_secret, utf8_id, utf8_ts, utf8_body).unwrap(),
        utf8_sig
    );
    let parsed: Value = verify_webhook(
        utf8_body,
        WebhookHeaderValues {
            id: utf8_id,
            timestamp: "1765195200",
            signature: utf8_sig,
        },
        utf8_secret,
        VerifyWebhookOptions::default().with_now(utf8_ts),
    )
    .unwrap();
    assert_eq!(parsed["data"]["label"], "Pro — 專業版");

    // Shared cross-SDK vector B: RFC 2104 >64-byte key (80 x 0x42)
    let long_secret = "whsec_QkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkI="; // gitleaks:allow
    let long_id = "msg_01m9long_key_vector"; // gitleaks:allow
    let long_body = r#"{"type":"events.ping","ok":true}"#;
    let long_sig = "v1,AtCWY9RHaHmyogC3uYT6URjE22x2u11CXQCHhpFYwsk=";
    assert_eq!(
        sign_webhook(long_secret, long_id, utf8_ts, long_body).unwrap(),
        long_sig
    );
    let mut header_map = [
        ("Webhook-Id", long_id),
        ("Webhook-Timestamp", "1765195200"),
        ("Webhook-Signature", long_sig),
    ];
    let ok_val: Value = verify_webhook(
        long_body,
        header_map,
        long_secret,
        VerifyWebhookOptions::default().with_now(utf8_ts),
    )
    .unwrap();
    assert_eq!(ok_val["ok"], true);
    header_map[2].1 = "v1,wrongsig";
    assert_eq!(
        verify_webhook::<Value, _>(
            long_body,
            header_map,
            long_secret,
            VerifyWebhookOptions::default().with_now(utf8_ts),
        )
        .unwrap_err()
        .code(),
        WebhookVerifyErrorCode::Signature
    );
}
