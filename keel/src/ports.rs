//! Host/backend-side Keel contracts (zero SDK, transport, or executor dependency).
//!
//! Two-side symmetry with `SylphxAI/keel` (`keel-commerce`):
//! - `keel-commerce` owns the client/game-loop synchronous poll ports (`sign_in`,
//!   `purchase`, `poll`) and the `GRANT_CONTRACT.md` wire format (`Store` wire names
//!   `ios`/`android`/`web`/`desktop`, `storekit-native:`/`play-native:` receipt
//!   prefixes, and JWS grant claims).
//! - `sylphx-keel::ports` owns the async host/server-side service ports that back a
//!   Keel title against Sylphx Platform, speaking that exact `GRANT_CONTRACT.md` wire
//!   contract without taking a private-registry dependency on `keel-commerce`.
use serde_json::Value;
use std::future::Future;

/// Distribution store matching `keel_commerce::iap::Store` and `grant::store_wire`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Store {
    AppStore,
    GooglePlay,
    Web,
    Desktop,
}
impl Store {
    /// Wire name in `GRANT_CONTRACT.md` (`platform` claim and validate body).
    pub const fn wire_name(self) -> &'static str {
        match self {
            Store::AppStore => "ios",
            Store::GooglePlay => "android",
            Store::Web => "web",
            Store::Desktop => "desktop",
        }
    }
    /// Parse a `GRANT_CONTRACT.md` `platform` wire name.
    pub fn from_wire(name: &str) -> Option<Self> {
        Some(match name {
            "ios" => Store::AppStore,
            "android" => Store::GooglePlay,
            "web" => Store::Web,
            "desktop" => Store::Desktop,
            _ => return None,
        })
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Purchase<'a> {
    pub user_id: &'a str,
    pub product_id: &'a str,
    pub store: Store,
    pub bundle_or_package: &'a str,
}
impl Purchase<'_> {
    pub(crate) fn is_valid(self) -> bool {
        [self.user_id, self.product_id, self.bundle_or_package]
            .iter()
            .all(|s| !s.trim().is_empty())
    }
}
pub trait AuthPort {
    type Error;
    fn subject(&self, token: &str, now: i64) -> Result<String, Self::Error>;
}
pub trait EntitlementPort {
    type Error;
    type Grant;
    fn verify(
        &self,
        token: &str,
        purchase: Purchase<'_>,
        now: i64,
    ) -> Result<Self::Grant, Self::Error>;
}
/// Returns an untrusted signed token. Verify separately before applying it.
pub trait IapPort {
    type Error;
    fn validate(
        &self,
        purchase: Purchase<'_>,
        receipt: &str,
    ) -> impl Future<Output = Result<String, Self::Error>> + Send;
}
pub trait FinOpsPort {
    type Error;
    fn record(&self, usage: Value) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}
pub trait ExperimentsPort {
    type Error;
    fn evaluate(
        &self,
        ids: &[&str],
        context: Value,
    ) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}
pub trait TelemetryPort {
    type Error;
    fn emit(&self, events: &[Value]) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}
/// Crash / error reporting port backed by Sylphx Observability (`observability.error_groups.capture`).
pub trait CrashPort {
    type Error;
    fn capture(
        &self,
        error_event: Value,
    ) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}
pub trait LiveConfigPort {
    type Error;
    fn snapshot(&self) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}
pub trait AiGatewayPort {
    type Error;
    fn complete(
        &self,
        model: &str,
        prompt: &str,
    ) -> impl Future<Output = Result<String, Self::Error>> + Send;
}
/// Verify a login response against the nonce retained by the host for this attempt.
pub trait OidcPort: AuthPort {
    fn id_subject(&self, token: &str, nonce: &str, now: i64) -> Result<String, Self::Error>;
}
/// Authoritative current access, distinct from offline proof of purchase.
pub trait AccessPort {
    type Error;
    fn entitled(
        &self,
        user: &str,
        feature: &str,
    ) -> impl Future<Output = Result<bool, Self::Error>> + Send;
}
pub trait ConditionalConfigPort: LiveConfigPort {
    fn snapshot_if_changed(
        &self,
        etag: Option<&str>,
    ) -> impl Future<Output = Result<Value, Self::Error>> + Send;
}
