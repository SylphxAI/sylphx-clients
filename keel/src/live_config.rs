//! Signed LiveOps documents on Platform Config. Publish a compact EdDSA JWS
//! as a string flag's `spec.default_value` (no targeting). Use `typ` =
//! `live-config+jwt`, a pinned Ed25519 `kid`, the configured issuer, the full
//! flag resource name as `aud`, Unix `iat`/`exp`, unsigned integer `version`
//! and a JSON object `config`. The snapshot ETag is only a cache validator.
use crate::{key_id, verify_with_keys, Expect, KeySet, Services, VerifyError};
use serde::Deserialize;
use serde_json::{json, Value};
use sylphx::{Error, Transport};

#[derive(Debug)]
pub enum FetchError {
    Platform(Error),
    InvalidSnapshot,
    Verification(VerifyError),
    Rollback,
}

#[derive(Deserialize)]
struct Snapshot {
    #[serde(default, alias = "notModified")]
    not_modified: bool,
    #[serde(default)]
    etag: String,
    #[serde(default, alias = "configFlags")]
    config_flags: Vec<Value>,
}

struct Verified {
    etag: String,
    expires: i64,
    issued: i64,
    version: u64,
    config: Value,
}

/// One pinned flag and its last verified revision. Keep this instance across polls.
pub struct LiveConfig<T> {
    services: Services<T>,
    keys: KeySet,
    expect: Expect,
    current: Option<Verified>,
}

impl<T: Transport> LiveConfig<T> {
    pub fn new(services: Services<T>, flag_id: &str, issuer: &str, mut keys: KeySet) -> Self {
        keys.keys
            .retain(|k| k.kty == "OKP" && k.crv == "Ed25519" && !k.kid.trim().is_empty());
        let expect = Expect {
            issuer: issuer.into(),
            audiences: vec![format!("{}/config_flags/{flag_id}", services.parent)],
            typ: Some("live-config+jwt".into()),
            leeway: std::time::Duration::ZERO,
        };
        Self {
            services,
            keys,
            expect,
            current: None,
        }
    }

    fn valid(&self, now: i64) -> Option<&Verified> {
        self.current
            .as_ref()
            .filter(|v| v.issued <= now && now < v.expires)
    }

    /// Last good document, including after a failed refresh, until expiry.
    pub fn cached(&self, now: i64) -> Option<&Value> {
        self.valid(now).map(|v| &v.config)
    }

    /// Poll using trusted Unix seconds. Never advance the ETag on a bad update.
    pub async fn fetch(&mut self, now: i64) -> Result<&Value, FetchError> {
        let args =
            json!({"parent":self.services.parent,"if_none_match":self.valid(now).map(|v| &v.etag)});
        let response = self
            .services
            .client
            .invoke("config.config_flags.snapshot", args)
            .await
            .map_err(FetchError::Platform)?;
        let snapshot: Snapshot =
            serde_json::from_value(response).map_err(|_| FetchError::InvalidSnapshot)?;
        if !snapshot.not_modified {
            self.current = Some(self.verify(snapshot, now)?);
        }
        self.cached(now).ok_or(FetchError::InvalidSnapshot)
    }

    fn verify(&self, snapshot: Snapshot, now: i64) -> Result<Verified, FetchError> {
        let audience = self.expect.audiences[0].as_str();
        let flag = snapshot
            .config_flags
            .iter()
            .find(|f| f["name"].as_str() == Some(audience))
            .ok_or(FetchError::InvalidSnapshot)?;
        let token = flag
            .pointer("/spec/default_value")
            .or_else(|| flag.pointer("/spec/defaultValue"))
            .and_then(Value::as_str)
            .ok_or(FetchError::InvalidSnapshot)?;
        if snapshot.etag.trim().is_empty()
            || self.expect.issuer.trim().is_empty()
            || key_id(token)
                .map_err(FetchError::Verification)?
                .trim()
                .is_empty()
        {
            return Err(FetchError::InvalidSnapshot);
        }
        let mut claims = verify_with_keys(token, &self.keys, &self.expect, now)
            .map_err(FetchError::Verification)?
            .0;
        if claims.get("iss").and_then(Value::as_str) != Some(self.expect.issuer.as_str())
            || claims.get("aud").and_then(Value::as_str) != Some(audience)
        {
            return Err(FetchError::InvalidSnapshot);
        }
        let version = claims
            .get("version")
            .and_then(Value::as_u64)
            .ok_or(FetchError::InvalidSnapshot)?;
        if self.current.as_ref().is_some_and(|v| version < v.version) {
            return Err(FetchError::Rollback);
        }
        Ok(Verified {
            etag: snapshot.etag,
            version,
            issued: claims
                .get("iat")
                .and_then(Value::as_i64)
                .ok_or(FetchError::InvalidSnapshot)?,
            expires: claims
                .get("exp")
                .and_then(Value::as_i64)
                .ok_or(FetchError::InvalidSnapshot)?,
            config: claims
                .remove("config")
                .filter(Value::is_object)
                .ok_or(FetchError::InvalidSnapshot)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
    use ed25519_dalek::{Signer, SigningKey};
    use std::{collections::VecDeque, sync::Mutex};
    use sylphx::{Client, HttpRequest, HttpResponse};

    const ENV: &str = "orgs/o/projects/p/envs/e";
    const FLAG: &str = "orgs/o/projects/p/envs/e/config_flags/live";
    struct Mock(Mutex<VecDeque<(&'static str, Value)>>);
    impl Transport for Mock {
        async fn send(&self, r: HttpRequest) -> Result<HttpResponse, Error> {
            assert_eq!(r.method, "GET");
            assert_eq!(r.path, format!("/v1/{ENV}/config_flags:snapshot"));
            let (etag, response) = self.0.lock().unwrap().pop_front().unwrap();
            if etag.is_empty() {
                assert!(r.query.is_empty());
            } else {
                assert_eq!(r.query, vec![("if_none_match".to_owned(), etag.to_owned())]);
            }
            Ok(HttpResponse {
                status: 200,
                body: response.to_string().into_bytes(),
                request_id: None,
            })
        }
    }
    fn live(responses: Vec<(&'static str, Value)>) -> LiveConfig<Mock> {
        let key = SigningKey::from_bytes(&[7; 32]);
        let keys = serde_json::from_value(json!({"keys":[{"kty":"OKP","crv":"Ed25519","kid":"k","x":B64.encode(key.verifying_key().as_bytes())}]})).unwrap();
        let services = Services::new(Client::new(Mock(Mutex::new(responses.into()))), ENV.into());
        LiveConfig::new(services, "live", "issuer", keys)
    }
    fn snapshot(seed: u8, version: u64, aud: &str) -> Value {
        let header = json!({"alg":"EdDSA","kid":"k","typ":"live-config+jwt"});
        let claims = json!({"iss":"issuer","aud":aud,"iat":10,"exp":20,"version":version,"config":{"coins":version}});
        let input = format!(
            "{}.{}",
            B64.encode(header.to_string()),
            B64.encode(claims.to_string())
        );
        let sig = SigningKey::from_bytes(&[seed; 32]).sign(input.as_bytes());
        let token = format!("{input}.{}", B64.encode(sig.to_bytes()));
        json!({"etag":format!("v{version}"),"config_flags":[{"name":FLAG,"spec":{"default_value":token}}]})
    }
    #[tokio::test]
    async fn only_verified_updates_advance_etag() {
        let mut source = live(vec![
            ("", snapshot(7, 2, FLAG)),
            ("v2", snapshot(8, 3, FLAG)),
            ("v2", snapshot(7, 1, FLAG)),
            ("v2", json!({"notModified":true})),
            ("", json!({"not_modified":true})),
        ]);
        assert_eq!(source.fetch(10).await.unwrap()["coins"], 2);
        assert!(matches!(
            source.fetch(11).await,
            Err(FetchError::Verification(VerifyError::Signature))
        ));
        assert!(matches!(source.fetch(12).await, Err(FetchError::Rollback)));
        assert_eq!(source.fetch(19).await.unwrap()["coins"], 2);
        assert!(source.fetch(20).await.is_err());
        assert!(source.cached(20).is_none());
    }
    #[tokio::test]
    async fn rejects_wrong_scope_unsigned_and_outside_validity() {
        for (now, response) in [
            (10, snapshot(7, 1, "other")),
            (9, snapshot(7, 1, FLAG)),
            (20, snapshot(7, 1, FLAG)),
            (10, json!({"etag":"bad","config":{}})),
        ] {
            let mut source = live(vec![("", response)]);
            assert!(source.fetch(now).await.is_err());
            assert!(source.cached(now).is_none());
        }
    }
}
