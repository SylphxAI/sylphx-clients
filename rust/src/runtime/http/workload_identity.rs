//! Zero-config credential & platform workload-identity resolution for `sylphx`.
//!
//! Resolves `SYLPHX_SECRET_URL` (`sylphx://<key>@<host>` or bare token) without
//! deprecation spam, infers canonical `orgs/{org}/projects/{project}/envs/{env}`
//! paths from runtime variables, and lazily exchanges a SPIFFE JWT-SVID (over
//! `SPIFFE_WORKLOAD_API_SOCKET` / `/spiffe-workload-api/spire-agent.sock` via
//! reqwest's Unix HTTP/2 transport) or mounted workload JWT at
//! `POST /v1/access/workload/token`.

use super::{classify_reqwest_error, Error};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_SPIFFE_SOCKET: &str = "/spiffe-workload-api/spire-agent.sock";
const WORKLOAD_TOKEN_AUDIENCE: &str = "sylphx-access-workload";
const MAX_REFRESH_SKEW: Duration = Duration::from_secs(30);
const DEFAULT_TOKEN_TTL: Duration = Duration::from_secs(300);
const MAX_TOKEN_TTL: Duration = Duration::from_secs(7_200);

/// Parsed `SYLPHX_SECRET_URL` components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedSecretUrl {
    pub api_key: String,
    pub base_url: Option<String>,
}

/// Parses `sylphx://<key>@<host>`, `https://<key>@<host>`, `http://<key>@<host>`,
/// or a bare key (`sylphx_sk_...`).
pub(crate) fn parse_secret_url(raw: &str) -> Option<ParsedSecretUrl> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Some(ParsedSecretUrl {
            api_key: trimmed.to_string(),
            base_url: None,
        });
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (userinfo, host) = authority.rsplit_once('@')?;
    let raw_key = userinfo
        .split_once(':')
        .map(|(u, p)| if u.is_empty() { p } else { u })
        .unwrap_or(userinfo);
    if raw_key.is_empty() {
        return None;
    }
    let http_scheme = if scheme.eq_ignore_ascii_case("http") {
        "http"
    } else {
        "https"
    };
    let base_url = (!host.is_empty()).then(|| format!("{http_scheme}://{host}"));
    Some(ParsedSecretUrl {
        api_key: raw_key.to_string(),
        base_url,
    })
}

/// Infers `orgs/{org}/projects/{project}/envs/{env}` from canonical runtime env vars.
pub(crate) fn infer_environment_from_env() -> Option<String> {
    if let Ok(direct) = std::env::var("SYLPHX_ENVIRONMENT") {
        let trimmed = direct.trim();
        let parts: Vec<&str> = trimmed.split('/').collect();
        if parts.len() == 6
            && parts[0] == "orgs"
            && parts[2] == "projects"
            && parts[4] == "envs"
            && !parts[1].is_empty()
            && !parts[3].is_empty()
            && !parts[5].is_empty()
        {
            return Some(trimmed.to_string());
        }
    }
    let org = env_non_empty("SYLPHX_ORG_ID").or_else(|| env_non_empty("SYLPHX_ORG_SLUG"))?;
    let project =
        env_non_empty("SYLPHX_PROJECT_ID").or_else(|| env_non_empty("SYLPHX_PROJECT_UID"))?;
    let env = env_non_empty("SYLPHX_ENVIRONMENT_ID")
        .or_else(|| env_non_empty("SYLPHX_ENVIRONMENT_UID"))
        .or_else(|| env_non_empty("SYLPHX_ENV").filter(|v| v.starts_with("env_")))?;
    Some(format!("orgs/{org}/projects/{project}/envs/{env}"))
}

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[derive(Clone)]
struct CachedWorkloadToken {
    api_key: String,
    environment: Option<String>,
    refresh_at: Instant,
}

impl std::fmt::Debug for CachedWorkloadToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CachedWorkloadToken")
            .field("api_key", &"[redacted]")
            .field("environment", &self.environment)
            .field("refresh_at", &self.refresh_at)
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct WorkloadIdentityProvider {
    socket_path: Option<String>,
    jwt_file: Option<String>,
    inline_jwt: Option<String>,
    services: Vec<String>,
    cache: Arc<tokio::sync::Mutex<Option<CachedWorkloadToken>>>,
}

impl std::fmt::Debug for WorkloadIdentityProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkloadIdentityProvider")
            .field("socket_path", &self.socket_path)
            .field("jwt_file", &self.jwt_file)
            .field("has_inline_jwt", &self.inline_jwt.is_some())
            .field("services", &self.services)
            .finish()
    }
}

impl WorkloadIdentityProvider {
    /// Detects platform workload identity from environment / SPIFFE socket.
    pub(crate) fn from_env() -> Option<Self> {
        let inline_jwt = env_non_empty("SYLPHX_WORKLOAD_JWT");
        let jwt_file = env_non_empty("SYLPHX_WORKLOAD_JWT_FILE").or_else(|| {
            let p = "/var/run/secrets/sylphx/token";
            Path::new(p).exists().then(|| p.to_string())
        });
        let raw_socket = env_non_empty("SPIFFE_WORKLOAD_API_SOCKET")
            .or_else(|| env_non_empty("SPIFFE_ENDPOINT_SOCKET"))
            .or_else(|| {
                Path::new(DEFAULT_SPIFFE_SOCKET)
                    .exists()
                    .then(|| DEFAULT_SPIFFE_SOCKET.to_string())
            });
        let socket_path = raw_socket.map(|s| {
            s.strip_prefix("unix://")
                .or_else(|| s.strip_prefix("unix:"))
                .unwrap_or(&s)
                .to_string()
        });
        if inline_jwt.is_none() && jwt_file.is_none() && socket_path.is_none() {
            return None;
        }
        let services = env_non_empty("SYLPHX_WORKLOAD_SERVICES")
            .map(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            socket_path,
            jwt_file,
            inline_jwt,
            services,
            cache: Arc::new(tokio::sync::Mutex::new(None)),
        })
    }

    pub(crate) fn cached_environment(&self) -> Option<String> {
        self.cache
            .try_lock()
            .ok()
            .and_then(|guard| guard.as_ref().and_then(|c| c.environment.clone()))
    }

    pub(crate) async fn resolve(
        &self,
        http: &reqwest::Client,
        base_url: &str,
    ) -> Result<String, Error> {
        let mut guard = self.cache.lock().await;
        if let Some(ref cached) = *guard {
            if Instant::now() < cached.refresh_at {
                return Ok(cached.api_key.clone());
            }
        }
        let svid = self.fetch_subject_jwt().await?;
        let resp = http
            .post(format!(
                "{}/v1/access/workload/token",
                base_url.trim_end_matches('/')
            ))
            .header(reqwest::header::ACCEPT, "application/json")
            .bearer_auth(&svid)
            .json(&serde_json::json!({ "services": self.services }))
            .send()
            .await
            .map_err(|e| classify_reqwest_error(&e))?;
        if !resp.status().is_success() {
            return Err(Error::Transport(format!(
                "[other] workload token exchange failed with HTTP {}",
                resp.status().as_u16()
            )));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| Error::Decode(format!("workload token response: {e}")))?;
        let api_key = body
            .get("api_key")
            .and_then(|v| v.as_str())
            .or_else(|| body.get("access_token").and_then(|v| v.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Error::Decode("workload token response missing api_key".into()))?
            .to_string();
        if api_key == svid {
            return Err(Error::Decode(
                "workload token response echoed subject JWT-SVID".into(),
            ));
        }
        let environment = body
            .get("environment")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let ttl = parse_response_ttl(&body)?;
        let skew = (ttl / 4).min(MAX_REFRESH_SKEW);
        *guard = Some(CachedWorkloadToken {
            api_key: api_key.clone(),
            environment,
            refresh_at: Instant::now() + ttl.saturating_sub(skew),
        });
        Ok(api_key)
    }

    async fn fetch_subject_jwt(&self) -> Result<String, Error> {
        if let Some(ref jwt) = self.inline_jwt {
            return Ok(jwt.clone());
        }
        if let Some(ref path) = self.jwt_file {
            let content = std::fs::read_to_string(path).map_err(|e| {
                Error::Transport(format!("[io] read workload JWT file `{path}`: {e}"))
            })?;
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_string());
            }
        }
        #[cfg(unix)]
        if let Some(ref socket) = self.socket_path {
            return fetch_spiffe_jwt_svid(socket).await;
        }
        Err(Error::InvalidArgument(
            "no workload identity credential available".into(),
        ))
    }
}

#[cfg(unix)]
async fn fetch_spiffe_jwt_svid(socket_path: &str) -> Result<String, Error> {
    let client = reqwest::Client::builder()
        .unix_socket(socket_path)
        .http2_prior_knowledge()
        .timeout(Duration::from_secs(3))
        .build()
        .map_err(|e| classify_reqwest_error(&e))?;
    let payload = encode_protobuf_string(1, WORKLOAD_TOKEN_AUDIENCE);
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.push(0u8);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    let resp = client
        .post("http://localhost/SpiffeWorkloadAPI/FetchJWTSVID")
        .header("content-type", "application/grpc")
        .header("te", "trailers")
        .header("workload.spiffe.io", "true")
        .body(frame)
        .send()
        .await
        .map_err(|e| classify_reqwest_error(&e))?;
    if !resp.status().is_success() {
        return Err(Error::Transport(format!(
            "[other] SPIFFE Workload API returned HTTP {}",
            resp.status().as_u16()
        )));
    }
    if let Some(status) = resp
        .headers()
        .get("grpc-status")
        .and_then(|v| v.to_str().ok())
    {
        if status != "0" {
            return Err(Error::Transport(format!(
                "[other] SPIFFE Workload API refused request (grpc-status={status})"
            )));
        }
    }
    let bytes = resp.bytes().await.map_err(|e| classify_reqwest_error(&e))?;
    decode_first_jwt_svid(&bytes).ok_or_else(|| {
        Error::Decode("SPIFFE Workload API FetchJWTSVID returned no JWT-SVID".into())
    })
}

fn parse_response_ttl(body: &serde_json::Value) -> Result<Duration, Error> {
    if let Some(raw) = body.get("expires_in") {
        let secs = raw
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
            .ok_or_else(|| {
                Error::Decode("workload token response has invalid expires_in".into())
            })?;
        return Ok(Duration::from_secs_f64(secs).min(MAX_TOKEN_TTL));
    }
    Ok(DEFAULT_TOKEN_TTL)
}

fn encode_protobuf_string(field_number: u8, value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(2 + bytes.len());
    out.push((field_number << 3) | 2);
    let mut len = bytes.len();
    while len >= 0x80 {
        out.push(((len & 0x7f) as u8) | 0x80);
        len >>= 7;
    }
    out.push(len as u8);
    out.extend_from_slice(bytes);
    out
}

fn decode_varint(buf: &[u8], mut pos: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    let mut shift = 0u32;
    while pos < buf.len() {
        let b = buf[pos];
        pos += 1;
        value |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
        if shift >= 63 {
            return None;
        }
    }
    None
}

fn decode_first_jwt_svid(frame: &[u8]) -> Option<String> {
    if frame.len() < 5 {
        return None;
    }
    let msg_len = u32::from_be_bytes([frame[1], frame[2], frame[3], frame[4]]) as usize;
    let body = frame.get(5..5 + msg_len)?;
    let mut pos = 0;
    while pos < body.len() {
        let (tag, next) = decode_varint(body, pos)?;
        pos = next;
        let field = tag >> 3;
        let wire = tag & 7;
        match wire {
            2 => {
                let (len, start) = decode_varint(body, pos)?;
                let slice = body.get(start..start + len)?;
                pos = start + len;
                if field == 1 {
                    let mut sub = 0;
                    while sub < slice.len() {
                        let (sub_tag, sub_next) = decode_varint(slice, sub)?;
                        sub = sub_next;
                        let sub_field = sub_tag >> 3;
                        let sub_wire = sub_tag & 7;
                        if sub_wire == 2 {
                            let (sub_len, sub_start) = decode_varint(slice, sub)?;
                            let sub_slice = slice.get(sub_start..sub_start + sub_len)?;
                            sub = sub_start + sub_len;
                            if sub_field == 2 {
                                return std::str::from_utf8(sub_slice).ok().map(str::to_string);
                            }
                        } else if sub_wire == 0 {
                            let (_, after) = decode_varint(slice, sub)?;
                            sub = after;
                        } else {
                            break;
                        }
                    }
                }
            }
            0 => {
                let (_, after) = decode_varint(body, pos)?;
                pos = after;
            }
            _ => break,
        }
    }
    None
}

#[cfg(test)]
mod tests;
