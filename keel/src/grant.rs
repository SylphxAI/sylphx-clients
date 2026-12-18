//! Offline and live-JWKS verification of Sylphx Money entitlement grants (`money-grant+jwt`).
use std::collections::BTreeMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sylphx::auth::verify::{key_id, verify_with_keys, Claims, Expect, Jwks as KeySet, VerifyError};

use crate::ports::{EntitlementPort, Purchase, Store};

/// Default Sylphx Money grant issuer (`https://api.sylphx.com/v1/money`).
pub const DEFAULT_GRANT_ISSUER: &str = "https://api.sylphx.com/v1/money";
/// Default JOSE `typ` header on Sylphx Money grants (`money-grant+jwt`).
pub const DEFAULT_GRANT_TYP: &str = "money-grant+jwt";

/// Store environment embedded in a verified grant (`environment` claim).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GrantEnvironment {
    Production,
    Sandbox,
}

/// Publisher-verified subscription snapshot matching `keel_commerce::grant::SubscriptionEntitlement`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscriptionSnapshot {
    pub expires_at: u64,
    pub auto_renew: bool,
    pub revoked: bool,
    pub revision: u64,
}

/// Publisher-verified non-consumable snapshot matching `keel_commerce::grant::NonConsumableEntitlement`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonConsumableSnapshot {
    pub revoked: bool,
    pub revision: u64,
}

/// Verified Money grant claims.
///
/// Authenticity is not automatically active access: call [`VerifiedGrant::has_access_at`]
/// (or inspect [`VerifiedGrant::subscription`] / [`VerifiedGrant::non_consumable`]) to check
/// revocation, snapshot revision, and paid period before unlocking features.
#[derive(Debug, Clone)]
pub struct VerifiedGrant {
    claims: Claims,
    platform: Store,
    environment: GrantEnvironment,
    quantity: u32,
    issued_at: u64,
    expires_at: u64,
    subscription: Option<SubscriptionSnapshot>,
    non_consumable: Option<NonConsumableSnapshot>,
}

impl VerifiedGrant {
    pub fn claims(&self) -> &Claims {
        &self.claims
    }

    pub fn subject(&self) -> &str {
        self.claims.subject().unwrap_or_default()
    }

    pub fn product_id(&self) -> &str {
        self.claims
            .get("product_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    /// Sylphx Money catalog product lookup key (`product` claim), when present.
    pub fn product_key(&self) -> Option<&str> {
        self.claims
            .get("product")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    /// Sylphx Money `store_purchase` resource name, when present.
    pub fn store_purchase(&self) -> Option<&str> {
        self.claims
            .get("store_purchase")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn platform(&self) -> Store {
        self.platform
    }

    pub fn bundle_or_package(&self) -> &str {
        self.claims
            .get("bundle_or_package")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn transaction_id(&self) -> &str {
        self.claims
            .get("transaction_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
    }

    pub fn original_transaction_id(&self) -> Option<&str> {
        self.claims
            .get("original_transaction_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn order_id(&self) -> Option<&str> {
        self.claims
            .get("order_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
    }

    pub fn quantity(&self) -> u32 {
        self.quantity
    }

    pub fn environment(&self) -> GrantEnvironment {
        self.environment
    }

    pub fn issued_at(&self) -> u64 {
        self.issued_at
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    /// Sylphx Money asset grant totals (`grants` claim: asset key -> decimal amount).
    pub fn grants(&self) -> BTreeMap<String, String> {
        self.claims
            .get("grants")
            .and_then(Value::as_object)
            .map(|obj| {
                obj.iter()
                    .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn subscription(&self) -> Option<SubscriptionSnapshot> {
        self.subscription
    }

    pub fn non_consumable(&self) -> Option<NonConsumableSnapshot> {
        self.non_consumable
    }

    /// Whether the verified entitlement grants active access at Unix timestamp `now`.
    ///
    /// - Subscription snapshot: active iff `!revoked && now < expires_at`.
    /// - Non-consumable snapshot: active iff `!revoked`.
    /// - Consumable / plain purchase grant (neither snapshot present): active while token
    ///   has not expired (`now < self.expires_at`).
    pub fn has_access_at(&self, now: u64) -> bool {
        if let Some(sub) = self.subscription {
            return !sub.revoked && now < sub.expires_at;
        }
        if let Some(nc) = self.non_consumable {
            return !nc.revoked;
        }
        now < self.expires_at
    }
}

/// Offline Ed25519 verifier for Sylphx Money grants (`money-grant+jwt`).
#[derive(Debug, Clone)]
pub struct GrantVerifier {
    keys: KeySet,
    issuer: String,
    typ: String,
    audience: String,
    product_ids: Vec<String>,
    leeway: Duration,
    sandbox: bool,
}

impl GrantVerifier {
    pub fn new(mut keys: KeySet, environment_id: &str, product_ids: Vec<String>) -> Self {
        keys.keys
            .retain(|k| k.kty == "OKP" && k.crv == "Ed25519" && !k.kid.is_empty());
        Self {
            keys,
            issuer: DEFAULT_GRANT_ISSUER.into(),
            typ: DEFAULT_GRANT_TYP.into(),
            audience: format!("sylphx:env:{environment_id}"),
            product_ids,
            leeway: Duration::ZERO,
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

    /// Configure clock skew leeway (matches `keel_commerce::grant::GrantPolicy::with_clock_skew_s`).
    pub fn with_leeway(mut self, leeway: Duration) -> Self {
        self.leeway = leeway;
        self
    }

    /// Permit sandbox/test-order grants (only for non-production test builds).
    pub fn allow_sandbox_for_tests(mut self) -> Self {
        self.sandbox = true;
        self
    }

    fn expect(&self) -> Expect {
        Expect {
            issuer: self.issuer.clone(),
            audiences: vec![self.audience.clone()],
            typ: Some(self.typ.clone()),
            leeway: self.leeway,
        }
    }

    pub(crate) fn validate_claims(
        &self,
        c: Claims,
        p: Purchase<'_>,
    ) -> Result<VerifiedGrant, VerifyError> {
        let invalid = || VerifyError::Malformed("invalid purchase binding".into());
        let field = |name: &str| c.get(name).and_then(Value::as_str);
        let environment = match field("environment") {
            Some("production") => GrantEnvironment::Production,
            Some("sandbox") if self.sandbox => GrantEnvironment::Sandbox,
            _ => return Err(invalid()),
        };
        let quantity = c
            .get("quantity")
            .and_then(Value::as_u64)
            .and_then(|q| u32::try_from(q).ok())
            .filter(|&q| q >= 1)
            .ok_or_else(invalid)?;
        // Match the SDK's signed timestamp range (`0..=i64::MAX`) so future `iat` is always checked.
        let issued_at = match c.get("iat").and_then(Value::as_i64) {
            Some(v @ 0..) => v as u64,
            _ => return Err(invalid()),
        };
        let expires_at = match c.get("exp").and_then(Value::as_i64) {
            Some(v @ 0..) => v as u64,
            _ => return Err(invalid()),
        };
        if expires_at < issued_at
            || field("iss") != Some(self.issuer.as_str())
            || field("aud") != Some(self.audience.as_str())
            || c.subject() != Some(p.user_id)
            || field("platform") != Some(p.store.wire_name())
            || field("bundle_or_package") != Some(p.bundle_or_package)
            || field("product_id") != Some(p.product_id)
            || field("transaction_id").is_none_or(|s| s.trim().is_empty())
        {
            return Err(invalid());
        }
        let subscription = match c.get("subscription") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<SubscriptionSnapshot>(v.clone())
                    .map_err(|_| VerifyError::Malformed("invalid subscription snapshot".into()))?,
            ),
        };
        let non_consumable = match c.get("non_consumable") {
            None | Some(Value::Null) => None,
            Some(v) => Some(
                serde_json::from_value::<NonConsumableSnapshot>(v.clone()).map_err(|_| {
                    VerifyError::Malformed("invalid non_consumable snapshot".into())
                })?,
            ),
        };
        Ok(VerifiedGrant {
            claims: c,
            platform: p.store,
            environment,
            quantity,
            issued_at,
            expires_at,
            subscription,
            non_consumable,
        })
    }
}

impl EntitlementPort for GrantVerifier {
    type Error = VerifyError;
    type Grant = VerifiedGrant;

    fn verify(&self, token: &str, p: Purchase<'_>, now: i64) -> Result<VerifiedGrant, VerifyError> {
        let invalid = || VerifyError::Malformed("invalid purchase binding".into());
        if !p.is_valid()
            || self.audience.ends_with(':')
            || !self.product_ids.iter().any(|id| id == p.product_id)
            || key_id(token)?.is_empty()
        {
            return Err(invalid());
        }
        let claims = verify_with_keys(token, &self.keys, &self.expect(), now)?;
        self.validate_claims(claims, p)
    }
}

/// Live-JWKS grant verifier backed by `sylphx::auth::verify::Verifier` (`{issuer}/jwks.json`).
#[cfg(feature = "http")]
pub struct LiveGrantVerifier {
    inner: sylphx::auth::verify::Verifier,
    policy: GrantVerifier,
}

#[cfg(feature = "http")]
impl LiveGrantVerifier {
    /// Fetch and cache Ed25519 grant signing keys from `{DEFAULT_GRANT_ISSUER}/jwks.json`.
    pub fn new(environment_id: &str, product_ids: Vec<String>) -> Self {
        Self::with_policy(GrantVerifier::new(
            KeySet { keys: vec![] },
            environment_id,
            product_ids,
        ))
    }

    /// Construct with a custom [`GrantVerifier`] policy (custom issuer, `typ`, leeway, or sandbox).
    pub fn with_policy(policy: GrantVerifier) -> Self {
        let jwks_url = format!("{}/jwks.json", policy.issuer.trim_end_matches('/'));
        let inner = sylphx::auth::verify::Verifier::with_jwks_url(policy.expect(), jwks_url);
        Self { inner, policy }
    }

    /// Override the JWKS endpoint URL explicitly.
    pub fn with_jwks_url(policy: GrantVerifier, jwks_url: impl Into<String>) -> Self {
        let inner = sylphx::auth::verify::Verifier::with_jwks_url(policy.expect(), jwks_url);
        Self { inner, policy }
    }

    /// Verify `token` asynchronously against cached/auto-refreshed JWKS and bind to `purchase`.
    pub async fn verify(
        &self,
        token: &str,
        purchase: Purchase<'_>,
    ) -> Result<VerifiedGrant, VerifyError> {
        let invalid = || VerifyError::Malformed("invalid purchase binding".into());
        if !purchase.is_valid()
            || self.policy.audience.ends_with(':')
            || !self
                .policy
                .product_ids
                .iter()
                .any(|id| id == purchase.product_id)
            || key_id(token)?.is_empty()
        {
            return Err(invalid());
        }
        let claims = self.inner.verify(token).await?;
        self.policy.validate_claims(claims, purchase)
    }
}
