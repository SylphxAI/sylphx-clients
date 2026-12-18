//! Keel host adapters. Supply separate, least-privilege SDK clients per capability.
pub mod ports;
use ports::*;
use serde_json::{json, Value};
use sylphx::auth::verify::{key_id, verify_with_keys, Claims};
pub use sylphx::auth::verify::{Expect, Jwks as KeySet, VerifyError};
use sylphx::{Client, Error, HttpRequest, Transport};

pub struct Auth {
    pub keys: KeySet,
    pub expect: Expect,
}
impl AuthPort for Auth {
    type Error = VerifyError;
    fn subject(&self, token: &str, now: i64) -> Result<String, VerifyError> {
        verify_with_keys(token, &self.keys, &self.expect, now)?
            .subject()
            .filter(|s| !s.trim().is_empty())
            .map(String::from)
            .ok_or_else(|| VerifyError::Malformed("missing subject".into()))
    }
}

const ISSUER: &str = "https://api.sylphx.com/v1/money";
pub struct GrantVerifier {
    keys: KeySet,
    audience: String,
    product_ids: Vec<String>,
    sandbox: bool,
}
impl GrantVerifier {
    pub fn new(mut keys: KeySet, environment_id: &str, product_ids: Vec<String>) -> Self {
        keys.keys
            .retain(|k| k.kty == "OKP" && k.crv == "Ed25519" && !k.kid.is_empty());
        Self {
            keys,
            audience: format!("sylphx:env:{environment_id}"),
            product_ids,
            sandbox: false,
        }
    }
    pub fn allow_sandbox_for_tests(mut self) -> Self {
        self.sandbox = true;
        self
    }
}
/// Authenticity is not access: check revocation, snapshot revision and paid period.
pub struct VerifiedGrant(Claims);
impl VerifiedGrant {
    pub fn claims(&self) -> &Claims {
        &self.0
    }
}
impl Purchase<'_> {
    fn valid(self) -> bool {
        [self.user_id, self.product_id, self.bundle_or_package]
            .iter()
            .all(|s| !s.trim().is_empty())
    }
}
impl EntitlementPort for GrantVerifier {
    type Error = VerifyError;
    type Grant = VerifiedGrant;
    fn verify(&self, token: &str, p: Purchase<'_>, now: i64) -> Result<VerifiedGrant, VerifyError> {
        let invalid = || VerifyError::Malformed("invalid purchase binding".into());
        if !p.valid()
            || self.audience.ends_with(':')
            || !self.product_ids.iter().any(|id| id == p.product_id)
            || key_id(token)?.is_empty()
        {
            return Err(invalid());
        }
        let expect = Expect {
            issuer: ISSUER.into(),
            audiences: vec![self.audience.clone()],
            typ: Some("money-grant+jwt".into()),
            leeway: std::time::Duration::ZERO,
        };
        let c = verify_with_keys(token, &self.keys, &expect, now)?;
        let field = |name: &str| c.get(name).and_then(Value::as_str);
        let platform = match p.store {
            Store::AppStore => "ios",
            Store::GooglePlay => "android",
        };
        if field("iss") != Some(ISSUER)
            || field("aud") != Some(&self.audience)
            || c.subject() != Some(p.user_id)
            || field("platform") != Some(platform)
            || field("bundle_or_package") != Some(p.bundle_or_package)
            || field("product_id") != Some(p.product_id)
            || field("transaction_id").is_none_or(|s| s.trim().is_empty())
            || !matches!(
                c.get("quantity").and_then(Value::as_u64),
                Some(1..=4294967295)
            )
            || c.get("iat").and_then(Value::as_u64).is_none()
            || !(field("environment") == Some("production")
                || self.sandbox && field("environment") == Some("sandbox"))
        {
            return Err(invalid());
        }
        Ok(VerifiedGrant(c))
    }
}

pub struct Services<T> {
    client: Client<T>,
    parent: String,
}
impl<T: Transport> Services<T> {
    pub fn new(client: Client<T>, parent: String) -> Self {
        Self { client, parent }
    }
}
fn required(v: &Value, path: &str) -> Result<String, Error> {
    v.pointer(path)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .ok_or_else(|| Error::InvalidArgument(format!("missing response field {path}")))
}
impl<T: Transport> IapPort for Services<T> {
    type Error = Error;
    async fn validate(&self, p: Purchase<'_>, receipt: &str) -> Result<String, Error> {
        if !p.valid() || receipt.trim().is_empty() {
            return Err(Error::InvalidArgument("missing purchase or receipt".into()));
        }
        let mut args = match p.store {
            Store::AppStore => json!({"store":"app_store","signed_transaction":receipt}),
            Store::GooglePlay => {
                json!({"store":"google_play","purchase_token":receipt,"product_id":p.product_id,"package_name":p.bundle_or_package})
            }
        };
        args["subject"] = json!({"end_user":p.user_id});
        args["parent"] = json!(self.parent);
        required(
            &self
                .client
                .invoke("money.store_purchases.client_verify", args)
                .await?,
            "/grant_token",
        )
    }
}
impl<T: Transport> FinOpsPort for Services<T> {
    type Error = Error;
    async fn record(&self, usage: Value) -> Result<Value, Error> {
        self.client
            .invoke(
                "money.usage_events.create",
                json!({"parent":self.parent,"usage_event":usage}),
            )
            .await
    }
}
impl<T: Transport> ExperimentsPort for Services<T> {
    type Error = Error;
    async fn evaluate(&self, ids: &[&str], context: Value) -> Result<Value, Error> {
        self.client
            .invoke(
                "config.config_flags.evaluate",
                json!({"parent":self.parent,"config_flags":ids,"context":context}),
            )
            .await
    }
}
impl<T: Transport> TelemetryPort for Services<T> {
    type Error = Error;
    async fn emit(&self, events: &[Value]) -> Result<Value, Error> {
        self.client
            .invoke(
                "analytics.analytics_events.batch",
                json!({"parent":self.parent,"events":events}),
            )
            .await
    }
}
impl<T: Transport> LiveConfigPort for Services<T> {
    type Error = Error;
    async fn snapshot(&self) -> Result<Value, Error> {
        self.client
            .invoke(
                "config.config_flags.snapshot",
                json!({"parent":self.parent}),
            )
            .await
    }
}
impl<T: Transport> AiGatewayPort for Services<T> {
    type Error = Error;
    async fn complete(&self, model: &str, prompt: &str) -> Result<String, Error> {
        let v = self
            .client
            .call(HttpRequest {
                method: "POST",
                path: "/v1/chat/completions".into(),
                query: vec![],
                body: Some(json!({"model":model,"messages":[{"role":"user","content":prompt}]})),
                mutation: true,
                origin: None,
                effect_ids: false,
            })
            .await?;
        required(&v, "/choices/0/message/content")
    }
}
