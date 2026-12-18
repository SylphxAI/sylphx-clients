//! Typed wire models aligning Keel host ports with Sylphx Platform Resource APIs.
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

/// Standard Sylphx Auth OIDC endpoints for wiring `keel_commerce::oidc::OidcConfig`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OidcEndpoints {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
    pub userinfo_endpoint: String,
    pub revocation_endpoint: String,
    pub introspection_endpoint: String,
    pub pushed_authorization_request_endpoint: String,
    pub device_authorization_endpoint: String,
}

impl OidcEndpoints {
    /// Default production Sylphx Auth issuer (`https://api.sylphx.com`).
    pub const DEFAULT_ISSUER: &'static str = "https://api.sylphx.com";

    /// Derive the standard Sylphx OIDC endpoints from an issuer base URL.
    pub fn for_issuer(issuer: impl Into<String>) -> Self {
        let base = issuer.into().trim_end_matches('/').to_owned();
        Self {
            authorization_endpoint: format!("{base}/v1/oauth/authorize"),
            token_endpoint: format!("{base}/v1/oauth/token"),
            jwks_uri: format!("{base}/v1/oauth/jwks.json"),
            userinfo_endpoint: format!("{base}/v1/oauth/userinfo"),
            revocation_endpoint: format!("{base}/v1/oauth/revoke"),
            introspection_endpoint: format!("{base}/v1/oauth/introspect"),
            pushed_authorization_request_endpoint: format!("{base}/v1/oauth/par"),
            device_authorization_endpoint: format!("{base}/v1/oauth/device_authorization"),
            issuer: base,
        }
    }
}

/// Which Money store-purchase verification door [`crate::Services`] calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum VerifyDoor {
    /// Server-side `money.store_purchases.verify` (`billing:write` secret key).
    /// Supports both App Store and Google Play for any end-user subject.
    #[default]
    Server,
    /// Client-side `money.store_purchases.client_verify` (`billing:client` publishable key).
    /// Restricted by Sylphx Money to Google Play purchases with an `inst_<uuid>` install subject.
    Client,
}

/// Structured result of store purchase validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedPurchase {
    /// Untrusted signed JWS grant token; verify via [`crate::GrantVerifier`] before use.
    pub grant_token: String,
    /// True when this transaction was already verified earlier (safe idempotent retry).
    pub already_verified: bool,
    /// Client-door completion state (`"acknowledged"`, `"consumed"`, `"retry"`, or empty).
    pub store_completion: String,
}

/// Subject billed for a FinOps usage event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsageSubject {
    EndUser(String),
    CustomerOrganization(String),
}

impl UsageSubject {
    pub(crate) fn to_wire(&self) -> Value {
        match self {
            UsageSubject::EndUser(id) => json!({ "end_user": id }),
            UsageSubject::CustomerOrganization(id) => json!({ "customer_organization": id }),
        }
    }

    pub(crate) fn is_valid(&self) -> bool {
        match self {
            UsageSubject::EndUser(id) | UsageSubject::CustomerOrganization(id) => {
                !id.trim().is_empty()
            }
        }
    }
}

/// Typed metered usage event matching Sylphx Money `UsageEvent` protojson schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub subject: UsageSubject,
    pub subject_proof: String,
    pub actor_proof: Option<String>,
    pub meter: String,
    pub quantity: i64,
    pub occurred_time: String,
}

impl UsageRecord {
    pub(crate) fn to_wire(&self) -> Result<Value, String> {
        if !self.subject.is_valid() {
            return Err("missing usage subject".into());
        }
        if self.subject_proof.trim().is_empty() {
            return Err("missing subject_proof".into());
        }
        if self.meter.trim().is_empty() {
            return Err("missing meter".into());
        }
        if self.occurred_time.trim().is_empty() {
            return Err("missing occurred_time".into());
        }
        let mut obj = Map::new();
        obj.insert("subject".into(), self.subject.to_wire());
        obj.insert("subject_proof".into(), json!(self.subject_proof));
        if let Some(actor) = self.actor_proof.as_deref().filter(|s| !s.trim().is_empty()) {
            obj.insert("actor_proof".into(), json!(actor));
        }
        obj.insert("meter".into(), json!(self.meter));
        // Sylphx Money `UsageEvent.quantity` is protojson int64 (decimal string on wire).
        obj.insert("quantity".into(), json!(self.quantity.to_string()));
        obj.insert("occurred_time".into(), json!(self.occurred_time));
        Ok(Value::Object(obj))
    }
}

/// Targeting context for Sylphx Config / Experiments evaluation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EvaluationContext {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub anonymous_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attributes: Option<Value>,
}

/// One evaluated config flag or experiment assignment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlagEvaluation {
    #[serde(default, alias = "configFlag")]
    pub config_flag: String,
    #[serde(default)]
    pub value: Value,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default, alias = "ruleIndex")]
    pub rule_index: Option<i32>,
}

/// Typed live-ops ruleset snapshot returned by `config.config_flags.snapshot`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveConfigSnapshot {
    #[serde(default)]
    pub etag: String,
    #[serde(default, alias = "notModified")]
    pub not_modified: bool,
    #[serde(default, alias = "configFlags")]
    pub config_flags: Vec<Value>,
    #[serde(default, alias = "configSegments")]
    pub config_segments: Vec<Value>,
    #[serde(default, alias = "pollInterval")]
    pub poll_interval: String,
}

/// Analytics consent state matching Sylphx Analytics `AnalyticsConsent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AnalyticsConsent {
    AnalyticsConsentUnspecified,
    AnalyticsConsentGranted,
    AnalyticsConsentDenied,
}

/// Typed product analytics event matching Sylphx Analytics `EventInput`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsEventInput {
    pub event_id: String,
    pub name: String,
    pub timestamp: String,
    pub anon_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_internal_qa: Option<bool>,
}

/// Typed batch payload for `analytics.analytics_events.batch`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnalyticsBatch {
    pub events: Vec<AnalyticsEventInput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub consent: Option<AnalyticsConsent>,
}

/// Stack frame inside a [`CrashReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashStackFrame {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub function: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column: Option<u32>,
}

/// Breadcrumb entry preceding a crash or error report.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashBreadcrumb {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub category: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub level: String,
}

/// Typed crash / error report matching Sylphx Observability `ErrorEvent`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashReport {
    pub event_time: String,
    pub exception_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub message: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub service_name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub release: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stack_frames: Vec<CrashStackFrame>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub breadcrumbs: Vec<CrashBreadcrumb>,
}

/// Chat role for Sylphx AI Gateway `/v1/chat/completions`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

/// Single chat message in a [`GenerateRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
        }
    }
}

/// Output format constraint for Sylphx AI Gateway `/v1/chat/completions`.
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseFormat {
    Text,
    JsonObject,
    JsonSchema {
        name: String,
        schema: Value,
        strict: bool,
    },
}

impl ResponseFormat {
    pub(crate) fn to_wire(&self) -> Value {
        match self {
            ResponseFormat::Text => json!({ "type": "text" }),
            ResponseFormat::JsonObject => json!({ "type": "json_object" }),
            ResponseFormat::JsonSchema {
                name,
                schema,
                strict,
            } => json!({
                "type": "json_schema",
                "json_schema": {
                    "name": name,
                    "schema": schema,
                    "strict": strict,
                }
            }),
        }
    }
}

/// Structured text-generation request aligned with `keel_infer::GenerateRequest`.
#[derive(Debug, Clone, PartialEq)]
pub struct GenerateRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub max_completion_tokens: Option<u32>,
    pub response_format: Option<ResponseFormat>,
}

impl GenerateRequest {
    pub fn new(model: impl Into<String>, messages: Vec<ChatMessage>) -> Self {
        Self {
            model: model.into(),
            messages,
            max_completion_tokens: None,
            response_format: None,
        }
    }

    pub fn with_max_completion_tokens(mut self, max_tokens: u32) -> Self {
        self.max_completion_tokens = Some(max_tokens);
        self
    }

    pub fn with_response_format(mut self, format: ResponseFormat) -> Self {
        self.response_format = Some(format);
        self
    }
}

/// Token usage accounting parsed from Sylphx AI Gateway responses (aligns with `keel_infer::TokenUsage`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
}

/// Structured AI Gateway response aligned with `keel_infer::GenerateResponse`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateResponse {
    pub text: String,
    pub model: String,
    pub finish_reason: Option<String>,
    pub usage: TokenUsage,
}
