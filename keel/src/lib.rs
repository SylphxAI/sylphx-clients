//! Keel host adapters backed by Sylphx Platform.
//!
//! Supply separate, least-privilege SDK clients per capability.
pub mod grant;
pub mod live_config;
pub mod ports;
pub mod telemetry;
pub mod types;

#[cfg(feature = "http")]
pub use grant::LiveGrantVerifier;
pub use grant::{
    GrantEnvironment, GrantVerifier, NonConsumableSnapshot, SubscriptionSnapshot, VerifiedGrant,
    DEFAULT_GRANT_ISSUER, DEFAULT_GRANT_TYP,
};
pub use ports::{
    AccessPort, AiGatewayPort, AuthPort, ConditionalConfigPort, CrashPort, EntitlementPort,
    ExperimentsPort, FinOpsPort, IapPort, LiveConfigPort, OidcPort, Purchase, Store, TelemetryPort,
};
use serde_json::{json, Map, Value};
use sylphx::auth::verify::{key_id, verify_with_keys, Claims};
pub use sylphx::auth::verify::{Expect, Jwks as KeySet, VerifyError};
use sylphx::{Client, Error, HttpRequest, Transport};
pub use types::{
    AnalyticsBatch, AnalyticsConsent, AnalyticsEventInput, ChatMessage, ChatRole, CrashBreadcrumb,
    CrashReport, CrashStackFrame, EvaluationContext, FlagEvaluation, GenerateRequest,
    GenerateResponse, LiveConfigSnapshot, OidcEndpoints, ResponseFormat, TokenUsage, UsageRecord,
    UsageSubject, ValidatedPurchase, VerifyDoor,
};

/// Offline OIDC / session JWT verifier implementing [`AuthPort`] and [`OidcPort`].
#[derive(Debug, Clone)]
pub struct Auth {
    pub keys: KeySet,
    pub expect: Expect,
}

impl Auth {
    pub fn new(keys: KeySet, expect: Expect) -> Self {
        Self { keys, expect }
    }

    /// Build a verifier expecting tokens from `issuer` for `audience`.
    pub fn for_issuer(
        keys: KeySet,
        issuer: impl Into<String>,
        audience: impl Into<String>,
    ) -> Self {
        Self {
            keys,
            expect: Expect::issuer(issuer).audience(audience),
        }
    }

    /// Verify `token` at Unix timestamp `now` and return all verified claims.
    pub fn verify_claims(&self, token: &str, now: i64) -> Result<Claims, VerifyError> {
        verify_with_keys(token, &self.keys, &self.expect, now)
    }
}

fn subject(claims: Claims) -> Result<String, VerifyError> {
    claims
        .subject()
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .ok_or_else(|| VerifyError::Malformed("missing subject".into()))
}

fn validate_oidc_claims(c: Claims, expect: &Expect, nonce: &str) -> Result<String, VerifyError> {
    let invalid = || VerifyError::Malformed("invalid ID token binding".into());
    let [client] = expect.audiences.as_slice() else {
        return Err(invalid());
    };
    let field = |key: &str| c.get(key).and_then(Value::as_str);
    if [nonce, client, &expect.issuer]
        .iter()
        .any(|v| v.trim().is_empty())
        || field("iss") != Some(&expect.issuer)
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

impl AuthPort for Auth {
    type Error = VerifyError;

    fn subject(&self, token: &str, now: i64) -> Result<String, VerifyError> {
        subject(self.verify_claims(token, now)?)
    }
}

impl OidcPort for Auth {
    // Configure a single client ID. The host must consume the nonce once.
    fn id_subject(&self, token: &str, nonce: &str, now: i64) -> Result<String, VerifyError> {
        let [client] = self.expect.audiences.as_slice() else {
            return Err(VerifyError::Malformed("invalid ID token binding".into()));
        };
        let _ = client;
        let c = verify_with_keys(token, &self.keys, &self.expect, now)?;
        validate_oidc_claims(c, &self.expect, nonce)
    }
}

/// Live-JWKS OIDC verifier wrapping `sylphx::auth::verify::Verifier` (`{issuer}/v1/oauth/jwks.json`).
#[cfg(feature = "http")]
pub struct LiveAuth {
    inner: sylphx::auth::verify::Verifier,
    expect: Expect,
}

#[cfg(feature = "http")]
impl LiveAuth {
    pub fn new(expect: Expect) -> Self {
        Self {
            inner: sylphx::auth::verify::Verifier::new(expect.clone()),
            expect,
        }
    }

    pub fn with_jwks_url(expect: Expect, jwks_url: impl Into<String>) -> Self {
        Self {
            inner: sylphx::auth::verify::Verifier::with_jwks_url(expect.clone(), jwks_url),
            expect,
        }
    }

    pub async fn verify_claims(&self, token: &str) -> Result<Claims, VerifyError> {
        self.inner.verify(token).await
    }

    pub async fn subject(&self, token: &str) -> Result<String, VerifyError> {
        subject(self.inner.verify(token).await?)
    }

    /// Verify a login ID token asynchronously against cached JWKS and bind to `nonce` + single client ID.
    pub async fn id_subject(&self, token: &str, nonce: &str) -> Result<String, VerifyError> {
        let c = self.inner.verify(token).await?;
        validate_oidc_claims(c, &self.expect, nonce)
    }
}

/// Sylphx Platform service adapter implementing Keel's async host ports.
pub struct Services<T> {
    client: Client<T>,
    parent: String,
    verify_door: VerifyDoor,
}

impl<T: Transport> Services<T> {
    /// Create a server-side adapter scoped to `parent` (`orgs/{org}/projects/{project}/envs/{env}`).
    ///
    /// Uses [`VerifyDoor::Server`] (`money.store_purchases.verify`) by default, supporting
    /// both App Store and Google Play receipts for any end-user subject.
    pub fn new(client: Client<T>, parent: String) -> Self {
        Self {
            client,
            parent,
            verify_door: VerifyDoor::Server,
        }
    }

    /// Route [`IapPort::validate`] through the publishable-key client door
    /// (`money.store_purchases.client_verify`, Google Play + `inst_<uuid>` subjects only).
    pub fn with_client_door(mut self) -> Self {
        self.verify_door = VerifyDoor::Client;
        self
    }

    pub fn parent(&self) -> &str {
        &self.parent
    }

    pub fn verify_door(&self) -> VerifyDoor {
        self.verify_door
    }

    fn require_parent(&self) -> Result<(), Error> {
        if self.parent.trim().is_empty() {
            return Err(Error::InvalidArgument("missing environment parent".into()));
        }
        Ok(())
    }

    /// Validate a store receipt and return the signed grant token plus idempotency/completion metadata.
    pub async fn validate_detailed(
        &self,
        p: Purchase<'_>,
        receipt: &str,
        account_token: Option<&str>,
    ) -> Result<ValidatedPurchase, Error> {
        self.require_parent()?;
        if !p.is_valid() {
            return Err(Error::InvalidArgument("missing purchase fields".into()));
        }
        // Accept both raw store tokens and `keel_commerce` GRANT_CONTRACT.md prefixed receipts,
        // rejecting mismatched store prefixes before hitting the transport.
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
        if self.verify_door == VerifyDoor::Client {
            if !is_install_subject(p.user_id) {
                return Err(Error::InvalidArgument(
                    "client_verify requires an install subject (`inst_<uuid>`)".into(),
                ));
            }
            if p.store != Store::GooglePlay {
                return Err(Error::InvalidArgument(format!(
                    "store_purchases.client_verify supports google_play only, got {}",
                    p.store.wire_name()
                )));
            }
        }
        let mut args = match p.store {
            Store::AppStore => json!({"store": "app_store", "signed_transaction": raw}),
            Store::GooglePlay => json!({
                "store": "google_play",
                "purchase_token": raw,
                "product_id": p.product_id,
                "package_name": p.bundle_or_package
            }),
            Store::Web | Store::Desktop => {
                return Err(Error::InvalidArgument(format!(
                    "store_purchases.verify does not verify {} store receipts",
                    p.store.wire_name()
                )));
            }
        };
        args["subject"] = json!({"end_user": p.user_id});
        args["parent"] = json!(self.parent);
        if self.verify_door == VerifyDoor::Client {
            if let Some(token) = account_token.filter(|s| !s.trim().is_empty()) {
                args["account_token"] = json!(token);
            }
        }
        let method = match self.verify_door {
            VerifyDoor::Server => "money.store_purchases.verify",
            VerifyDoor::Client => "money.store_purchases.client_verify",
        };
        let resp = self.client.invoke(method, args).await?;
        let grant_token = required(&resp, "/grant_token")?;
        let already_verified = resp
            .get("already_verified")
            .or_else(|| resp.get("alreadyVerified"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let store_completion = resp
            .get("store_completion")
            .or_else(|| resp.get("storeCompletion"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        Ok(ValidatedPurchase {
            grant_token,
            already_verified,
            store_completion,
        })
    }

    /// Record a typed FinOps usage event (`money.usage_events.create`).
    pub async fn record_usage(&self, record: &UsageRecord) -> Result<Value, Error> {
        let wire = record.to_wire().map_err(Error::InvalidArgument)?;
        self.record(wire).await
    }

    /// Batch-ingest FinOps usage events (`money.usage_events.batch_ingest`).
    pub async fn batch_ingest_usage(&self, events: &[Value]) -> Result<Value, Error> {
        self.require_parent()?;
        if events.is_empty() {
            return Err(Error::InvalidArgument("usage event batch is empty".into()));
        }
        self.client
            .invoke(
                "money.usage_events.batch_ingest",
                json!({"parent": self.parent, "events": events}),
            )
            .await
    }

    /// Evaluate flags/experiments with typed context and typed evaluation rows.
    pub async fn evaluate_typed(
        &self,
        ids: &[&str],
        context: &EvaluationContext,
    ) -> Result<Vec<FlagEvaluation>, Error> {
        let ctx = serde_json::to_value(context)
            .map_err(|e| Error::InvalidArgument(format!("serialize context: {e}")))?;
        let resp = self.evaluate(ids, ctx).await?;
        let raw = resp
            .get("evaluations")
            .cloned()
            .unwrap_or_else(|| Value::Array(vec![]));
        serde_json::from_value(raw)
            .map_err(|e| Error::InvalidArgument(format!("decode evaluations: {e}")))
    }

    /// Fetch a live-ops ruleset snapshot with optional conditional `if_none_match` ETag.
    pub async fn snapshot_if_none_match(
        &self,
        etag: Option<&str>,
    ) -> Result<LiveConfigSnapshot, Error> {
        let resp = self
            .snapshot_if_changed(etag.filter(|s| !s.trim().is_empty()))
            .await?;
        serde_json::from_value(resp)
            .map_err(|e| Error::InvalidArgument(format!("decode snapshot: {e}")))
    }

    /// Emit a typed analytics event batch with optional `sent_time` and explicit consent.
    pub async fn emit_batch(&self, batch: &AnalyticsBatch) -> Result<Value, Error> {
        self.require_parent()?;
        if batch.events.is_empty() {
            return Err(Error::InvalidArgument("analytics batch is empty".into()));
        }
        let mut body = Map::new();
        body.insert("parent".into(), json!(self.parent));
        body.insert(
            "events".into(),
            serde_json::to_value(&batch.events)
                .map_err(|e| Error::InvalidArgument(format!("serialize events: {e}")))?,
        );
        if let Some(sent_time) = batch.sent_time.as_deref().filter(|s| !s.trim().is_empty()) {
            body.insert("sent_time".into(), json!(sent_time));
        }
        if let Some(consent) = batch.consent {
            body.insert(
                "consent".into(),
                serde_json::to_value(consent)
                    .map_err(|e| Error::InvalidArgument(format!("serialize consent: {e}")))?,
            );
        }
        self.client
            .invoke("analytics.analytics_events.batch", Value::Object(body))
            .await
    }

    /// Capture a typed crash / error report (`observability.error_groups.capture`).
    pub async fn capture_report(&self, report: &CrashReport) -> Result<Value, Error> {
        if report.event_time.trim().is_empty() || report.exception_type.trim().is_empty() {
            return Err(Error::InvalidArgument(
                "crash report requires event_time and exception_type".into(),
            ));
        }
        let wire = serde_json::to_value(report)
            .map_err(|e| Error::InvalidArgument(format!("serialize crash report: {e}")))?;
        self.capture(wire).await
    }

    /// Run a structured chat-completion request against Sylphx AI Gateway (`/v1/chat/completions`),
    /// returning text, finish reason, and parsed [`TokenUsage`].
    pub async fn generate(&self, req: &GenerateRequest) -> Result<GenerateResponse, Error> {
        if req.model.trim().is_empty() || req.messages.is_empty() {
            return Err(Error::InvalidArgument(
                "generate request requires model and at least one message".into(),
            ));
        }
        let mut body = Map::new();
        body.insert("model".into(), json!(req.model));
        body.insert(
            "messages".into(),
            serde_json::to_value(&req.messages)
                .map_err(|e| Error::InvalidArgument(format!("serialize messages: {e}")))?,
        );
        if let Some(max_tokens) = req.max_completion_tokens {
            body.insert("max_completion_tokens".into(), json!(max_tokens));
        }
        if let Some(format) = &req.response_format {
            body.insert("response_format".into(), format.to_wire());
        }
        let v = self
            .client
            .call(HttpRequest {
                method: "POST",
                path: "/v1/chat/completions".into(),
                query: vec![],
                body: Some(Value::Object(body)),
                mutation: true,
                origin: None,
                effect_ids: false,
            })
            .await?;
        let text = required(&v, "/choices/0/message/content")?;
        let model = v
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or(&req.model)
            .to_owned();
        let finish_reason = v
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
            .map(String::from);
        let usage = parse_token_usage(&v);
        Ok(GenerateResponse {
            text,
            model,
            finish_reason,
            usage,
        })
    }
}

fn required(v: &Value, path: &str) -> Result<String, Error> {
    v.pointer(path)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .ok_or_else(|| Error::InvalidArgument(format!("missing response field {path}")))
}

fn parse_token_usage(v: &Value) -> TokenUsage {
    let u64_at = |ptr: &str| v.pointer(ptr).and_then(Value::as_u64).unwrap_or(0);
    let input_tokens = u64_at("/usage/prompt_tokens");
    let cached_input_tokens = u64_at("/usage/prompt_tokens_details/cached_tokens");
    let output_tokens = u64_at("/usage/completion_tokens");
    let total_tokens = v
        .pointer("/usage/total_tokens")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));
    TokenUsage {
        input_tokens,
        cached_input_tokens,
        output_tokens,
        total_tokens,
    }
}

fn is_install_subject(id: &str) -> bool {
    let Some(uuid) = id.strip_prefix("inst_") else {
        return false;
    };
    let b = uuid.as_bytes();
    b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, &c)| matches!(i, 8 | 13 | 18 | 23) || matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

impl<T: Transport> AccessPort for Services<T> {
    type Error = Error;

    async fn entitled(&self, user: &str, feature: &str) -> Result<bool, Error> {
        use sylphx::money::{CheckEntitlementRequest, Subject};
        self.require_parent()?;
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
        Ok(self.validate_detailed(p, receipt, None).await?.grant_token)
    }
}

impl<T: Transport> FinOpsPort for Services<T> {
    type Error = Error;

    async fn record(&self, usage: Value) -> Result<Value, Error> {
        self.require_parent()?;
        self.client
            .invoke(
                "money.usage_events.create",
                json!({"parent": self.parent, "usage_event": usage}),
            )
            .await
    }
}

impl<T: Transport> ExperimentsPort for Services<T> {
    type Error = Error;

    async fn evaluate(&self, ids: &[&str], context: Value) -> Result<Value, Error> {
        self.require_parent()?;
        self.client
            .invoke(
                "config.config_flags.evaluate",
                json!({"parent": self.parent, "config_flags": ids, "context": context}),
            )
            .await
    }
}

impl<T: Transport> TelemetryPort for Services<T> {
    type Error = Error;

    async fn emit(&self, events: &[Value]) -> Result<Value, Error> {
        self.require_parent()?;
        if events.is_empty() {
            return Err(Error::InvalidArgument(
                "analytics event batch is empty".into(),
            ));
        }
        self.client
            .invoke(
                "analytics.analytics_events.batch",
                json!({"parent": self.parent, "events": events}),
            )
            .await
    }
}

impl<T: Transport> CrashPort for Services<T> {
    type Error = Error;

    async fn capture(&self, error_event: Value) -> Result<Value, Error> {
        self.require_parent()?;
        self.client
            .invoke(
                "observability.error_groups.capture",
                json!({"parent": self.parent, "error_event": error_event}),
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
        self.require_parent()?;
        self.client
            .invoke(
                "config.config_flags.snapshot",
                json!({"parent": self.parent, "if_none_match": etag}),
            )
            .await
    }
}

impl<T: Transport> AiGatewayPort for Services<T> {
    type Error = Error;

    async fn complete(&self, model: &str, prompt: &str) -> Result<String, Error> {
        if model.trim().is_empty() || prompt.trim().is_empty() {
            return Err(Error::InvalidArgument(
                "complete requires non-empty model and prompt".into(),
            ));
        }
        let resp = self
            .generate(&GenerateRequest::new(
                model,
                vec![ChatMessage::user(prompt)],
            ))
            .await?;
        Ok(resp.text)
    }
}
