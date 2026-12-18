//! Keel host adapters. Supply separate, least-privilege SDK clients per capability.
pub mod live_config;
pub mod ports;
pub mod telemetry;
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
        subject(verify_with_keys(token, &self.keys, &self.expect, now)?)
    }
}
fn subject(claims: Claims) -> Result<String, VerifyError> {
    claims
        .subject()
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .ok_or_else(|| VerifyError::Malformed("missing subject".into()))
}
impl OidcPort for Auth {
    // Configure a single client ID. The host must consume the nonce once.
    fn id_subject(&self, token: &str, nonce: &str, now: i64) -> Result<String, VerifyError> {
        let invalid = || VerifyError::Malformed("invalid ID token binding".into());
        let [client] = self.expect.audiences.as_slice() else {
            return Err(invalid());
        };
        let c = verify_with_keys(token, &self.keys, &self.expect, now)?;
        let field = |key: &str| c.get(key).and_then(Value::as_str);
        if [nonce, client, &self.expect.issuer]
            .iter()
            .any(|v| v.trim().is_empty())
            || field("iss") != Some(&self.expect.issuer)
            || field("nonce") != Some(nonce)
            || c.get("iat").and_then(Value::as_i64).is_none()
            || (c.get("azp").is_some() && field("azp") != Some(client))
            || c.get("aud")
                .and_then(Value::as_array)
                .is_some_and(|a| a.len() != 1)
        {
            return Err(invalid());
        }
        subject(c)
    }
}

const DEFAULT_ISSUER: &str = "https://api.sylphx.com/v1/money";
const DEFAULT_TYP: &str = "money-grant+jwt";
pub struct GrantVerifier {
    keys: KeySet,
    issuer: String,
    typ: String,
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
            issuer: DEFAULT_ISSUER.into(),
            typ: DEFAULT_TYP.into(),
            audience: format!("sylphx:env:{environment_id}"),
            product_ids,
            sandbox: false,
        }
    }
    /// Override the expected `iss` claim (matches `keel_commerce::grant::GrantPolicy`).
    pub fn with_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.issuer = issuer.into();
        self
    }
    /// Override the expected JOSE `typ` header (matches `keel_commerce::grant::GrantPolicy`).
    pub fn with_typ(mut self, typ: impl Into<String>) -> Self {
        self.typ = typ.into();
        self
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
            issuer: self.issuer.clone(),
            audiences: vec![self.audience.clone()],
            typ: Some(self.typ.clone()),
            leeway: std::time::Duration::ZERO,
        };
        let c = verify_with_keys(token, &self.keys, &expect, now)?;
        let field = |name: &str| c.get(name).and_then(Value::as_str);
        if field("iss") != Some(self.issuer.as_str())
            || field("aud") != Some(&self.audience)
            || c.subject() != Some(p.user_id)
            || field("platform") != Some(p.store.wire_name())
            || field("bundle_or_package") != Some(p.bundle_or_package)
            || field("product_id") != Some(p.product_id)
            || field("transaction_id").is_none_or(|s| s.trim().is_empty())
            || !matches!(
                c.get("quantity").and_then(Value::as_u64),
                Some(1..=4294967295)
            )
            // Match the SDK's signed timestamp range so it always checks future iat.
            || !matches!(c.get("iat").and_then(Value::as_i64), Some(0..))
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
impl<T: Transport> AccessPort for Services<T> {
    type Error = Error;
    async fn entitled(&self, user: &str, feature: &str) -> Result<bool, Error> {
        use sylphx::money::{CheckEntitlementRequest, Subject};
        if user.trim().is_empty() || feature.trim().is_empty() {
            return Err(Error::InvalidArgument("missing user or feature".into()));
        }
        let mut subject = Subject::default();
        subject.end_user = Some(user.into());
        let mut request = CheckEntitlementRequest::default();
        request.parent = self.parent.clone();
        request.subject = Some(subject);
        request.feature = feature.into();
        Ok(self
            .client
            .money()
            .entitlement_grants()
            .check(request)
            .await?
            .entitled)
    }
}
impl<T: Transport> IapPort for Services<T> {
    type Error = Error;
    async fn validate(&self, p: Purchase<'_>, receipt: &str) -> Result<String, Error> {
        if !p.valid() {
            return Err(Error::InvalidArgument("missing purchase fields".into()));
        }
        // Accept both raw store tokens and `keel_commerce` GRANT_CONTRACT.md prefixed receipts.
        let (store, raw) = if let Some(raw) = receipt.strip_prefix("storekit-native:") {
            (Store::AppStore, raw)
        } else if let Some(raw) = receipt.strip_prefix("play-native:") {
            (Store::GooglePlay, raw)
        } else {
            (p.store, receipt)
        };
        if store != p.store || raw.trim().is_empty() {
            return Err(Error::InvalidArgument(
                "empty receipt or mismatched store".into(),
            ));
        }
        let mut args = match p.store {
            Store::AppStore => json!({"store":"app_store","signed_transaction":raw}),
            Store::GooglePlay => {
                json!({"store":"google_play","purchase_token":raw,"product_id":p.product_id,"package_name":p.bundle_or_package})
            }
            Store::Web | Store::Desktop => {
                return Err(Error::InvalidArgument(format!(
                    "store_purchases.verify does not verify {} store receipts",
                    p.store.wire_name()
                )));
            }
        };
        args["subject"] = json!({"end_user":p.user_id});
        args["parent"] = json!(self.parent);
        required(
            &self
                .client
                .invoke("money.store_purchases.verify", args)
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
        self.snapshot_if_changed(None).await
    }
}
impl<T: Transport> ConditionalConfigPort for Services<T> {
    async fn snapshot_if_changed(&self, etag: Option<&str>) -> Result<Value, Error> {
        self.client
            .invoke(
                "config.config_flags.snapshot",
                json!({"parent":self.parent,"if_none_match":etag}),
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
