//! Host contracts. No SDK, transport, or executor dependency.
use serde_json::Value;
use std::future::Future;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Store {
    AppStore,
    GooglePlay,
}
#[derive(Clone, Copy)]
pub struct Purchase<'a> {
    pub user_id: &'a str,
    pub product_id: &'a str,
    pub store: Store,
    pub bundle_or_package: &'a str,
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
