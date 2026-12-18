//! Standard Keel port trait implementations backed by [`crate::Services`].

use serde_json::{json, Value};
use sylphx::{Error, Transport};

use crate::ports::{
    AccessPort, AiGatewayPort, ConditionalConfigPort, CrashPort, ExperimentsPort, FinOpsPort,
    IapPort, LiveConfigPort, Purchase, TelemetryPort,
};
use crate::types::{ChatMessage, GenerateRequest};
use crate::Services;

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
