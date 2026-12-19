use super::{
    retired_base_url, Error, HttpRequest, ResponseStream, StreamTransport, DEFAULT_BASE_URL,
};
use futures_util::StreamExt;
mod delay;
mod retry;
mod unary;
mod workload_identity;
const DEFAULT_SOCKET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The production transport: HTTPS to `https://api.sylphx.com` (spec §3.1).
#[derive(Debug, Clone)]
pub struct HttpTransport {
    http: reqwest::Client,
    base_url: String,
    api_key: Option<String>,
    publishable_key: Option<String>,
    api_version: Option<String>,
    timeout: Option<std::time::Duration>,
    deadline: Option<std::time::Instant>,
    max_retries: u32,
    observe_in_progress: bool,
    max_response_bytes: Option<usize>,
    default_headers: Vec<(String, String)>,
    origins: std::collections::BTreeMap<String, String>,
    workload_identity: Option<workload_identity::WorkloadIdentityProvider>,
}

/// Configures an [`HttpTransport`].
#[derive(Debug, Clone, Default)]
pub struct HttpTransportBuilder {
    base_url: Option<String>,
    api_key: Option<String>,
    publishable_key: Option<String>,
    api_version: Option<String>,
    timeout: Option<std::time::Duration>,
    max_retries: Option<u32>,
    observe_in_progress: Option<bool>,
    max_response_bytes: Option<usize>,
    default_headers: Vec<(String, String)>,
    origins: std::collections::BTreeMap<String, String>,
    http: Option<reqwest::Client>,
}

impl HttpTransportBuilder {
    /// Defaults to `https://api.sylphx.com`.
    pub fn base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Replaces a protocol surface's default origin, e.g. an Auth instance on
    /// a custom domain: `.origin("https://api.sylphx.com", "https://auth.example.com")`.
    /// Platform effect-ID methods use the base URL instead.
    pub fn origin(mut self, default: impl Into<String>, replacement: impl Into<String>) -> Self {
        self.origins.insert(default.into(), replacement.into());
        self
    }
    /// A Sylphx Access key (`sylphx_sk_…`) or OAuth access token.
    pub fn api_key(mut self, key: impl Into<String>) -> Self {
        self.api_key = Some(key.into());
        self
    }
    /// A Sylphx environment publishable key (`sylphx_pk_…`), sent as
    /// `X-Sylphx-Key` on browser/end-user protocol doors when `api_key`
    /// carries an end-user token (or as `Authorization: Bearer` when
    /// `api_key` is unset). Refuses secret keys at `build()`.
    pub fn publishable_key(mut self, key: impl Into<String>) -> Self {
        self.publishable_key = Some(key.into());
        self
    }
    /// Pins `Sylphx-Version` (spec §5); by default the key's or org's pin applies.
    pub fn api_version(mut self, date: impl Into<String>) -> Self {
        self.api_version = Some(date.into());
        self
    }
    /// The whole-call deadline, including response bodies and retries, for every
    /// origin. Without this setting, each exchange is bounded to 120s while
    /// accepted effects can be observed until terminal. Explicit deadlines are sent as
    /// `Sylphx-Request-Timeout` only to the Resource API.
    pub fn timeout(mut self, timeout: std::time::Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }
    /// Retries of a retryable answer; default 3.
    pub fn max_retries(mut self, n: u32) -> Self {
        self.max_retries = Some(n);
        self
    }
    /// Whether `409 IDEMPOTENCY_IN_PROGRESS` automatically polls until completion
    /// independently of `max_retries`; default `true`. Set `false` to return
    /// `409 IDEMPOTENCY_IN_PROGRESS` immediately when `max_retries(0)` is set.
    pub fn observe_in_progress(mut self, enabled: bool) -> Self {
        self.observe_in_progress = Some(enabled);
        self
    }
    /// Adds a default header sent on every unary and streaming request. Replay keys must be set per call.
    pub fn default_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.default_headers.push((name.into(), value.into()));
        self
    }
    /// Caps the maximum buffered response body size in bytes for unary calls.
    pub fn max_response_bytes(mut self, bytes: usize) -> Self {
        self.max_response_bytes = Some(bytes);
        self
    }
    /// A preconfigured reqwest client (proxies, extra roots). Configure its
    /// connect and total socket timeouts; `timeout` still bounds the whole call.
    pub fn http_client(mut self, client: reqwest::Client) -> Self {
        self.http = Some(client);
        self
    }
    pub fn build(self) -> Result<HttpTransport, Error> {
        if self
            .default_headers
            .iter()
            .any(|(name, _)| retry::identity_header(name))
        {
            return Err(Error::InvalidArgument(
                "Replay keys must be set per call, not as default headers".into(),
            ));
        }
        let http = match self.http {
            Some(c) => c,
            None => reqwest::Client::builder()
                .user_agent(concat!("sylphx-rust/", env!("CARGO_PKG_VERSION")))
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(std::time::Duration::from_secs(5))
                .timeout(DEFAULT_SOCKET_TIMEOUT)
                .build()
                .map_err(|e| classify_reqwest_error(&e))?,
        };
        let publishable_key = match self.publishable_key {
            Some(ref k) if !k.is_empty() => {
                if !k.starts_with("sylphx_pk_") {
                    return Err(Error::InvalidArgument(
                        "publishable_key must start with `sylphx_pk_`".into(),
                    ));
                }
                Some(k.clone())
            }
            _ => self
                .api_key
                .as_ref()
                .filter(|k| k.starts_with("sylphx_pk_"))
                .cloned(),
        };
        let api_key = self
            .api_key
            .filter(|k| !k.is_empty())
            .or_else(|| publishable_key.clone());
        Ok(HttpTransport {
            http,
            base_url: self
                .base_url
                .filter(|url| !retired_base_url(url))
                .unwrap_or_else(|| DEFAULT_BASE_URL.to_string())
                .trim_end_matches('/')
                .to_string(),
            api_key,
            publishable_key,
            api_version: self.api_version,
            timeout: self.timeout,
            deadline: None,
            max_retries: self.max_retries.unwrap_or(3),
            observe_in_progress: self.observe_in_progress.unwrap_or(true),
            max_response_bytes: self.max_response_bytes,
            default_headers: self.default_headers,
            origins: self.origins,
            workload_identity: None,
        })
    }
}

impl HttpTransport {
    pub fn builder() -> HttpTransportBuilder {
        HttpTransportBuilder::default()
    }

    /// Zero-config client initialization from environment:
    /// 1. `SYLPHX_API_KEY` or `SYLPHX_SECRET_URL` (`sylphx://<key>@<host>` or bare token)
    /// 2. `SYLPHX_PUBLISHABLE_KEY`
    /// 3. Platform workload identity (SPIFFE socket `/spiffe-workload-api/spire-agent.sock`
    ///    or `SYLPHX_WORKLOAD_JWT[_FILE]`, exchanged lazily via `/v1/access/workload/token`).
    ///
    /// Optional overrides: `SYLPHX_BASE_URL`, `SYLPHX_API_VERSION`.
    /// `SYLPHX_URL` (retired per-project URL) is ignored with a warning.
    pub fn from_env() -> Result<Self, Error> {
        if std::env::var("SYLPHX_URL").is_ok_and(|v| !v.is_empty()) {
            eprintln!(
                "sylphx: SYLPHX_URL is retired and ignored; the SDK uses SYLPHX_SECRET_URL / \
                 SYLPHX_API_KEY (or automatic workload identity) and https://api.sylphx.com"
            );
        }
        let secret_url = std::env::var("SYLPHX_SECRET_URL")
            .ok()
            .and_then(|v| workload_identity::parse_secret_url(&v));
        let explicit_key = std::env::var("SYLPHX_API_KEY")
            .ok()
            .filter(|k| !k.is_empty())
            .or_else(|| secret_url.as_ref().map(|s| s.api_key.clone()))
            .or_else(|| {
                std::env::var("SYLPHX_PUBLISHABLE_KEY")
                    .ok()
                    .filter(|k| !k.is_empty())
            });
        let workload = if explicit_key.is_none() {
            workload_identity::WorkloadIdentityProvider::from_env()
        } else {
            None
        };
        if explicit_key.is_none() && workload.is_none() {
            return Err(Error::InvalidArgument(
                "SYLPHX_API_KEY / SYLPHX_SECRET_URL is not set and no workload identity socket was found".into(),
            ));
        }
        let mut b = Self::builder();
        if let Some(key) = explicit_key {
            b = b.api_key(key);
        }
        if let Some(url) = std::env::var("SYLPHX_BASE_URL")
            .ok()
            .filter(|u| !u.is_empty())
            .or_else(|| secret_url.and_then(|s| s.base_url))
        {
            b = b.base_url(url);
        }
        if let Some(v) = std::env::var("SYLPHX_API_VERSION")
            .ok()
            .filter(|v| !v.is_empty())
        {
            b = b.api_version(v);
        }
        let mut transport = b.build()?;
        transport.workload_identity = workload;
        Ok(transport)
    }

    /// Best-known canonical environment resource path (`orgs/{org}/projects/{project}/envs/{env}`).
    pub fn resolved_environment(&self) -> Option<String> {
        self.workload_identity
            .as_ref()
            .and_then(|w| w.cached_environment())
            .or_else(workload_identity::infer_environment_from_env)
    }

    pub(crate) async fn resolve_bearer_token(&self) -> Result<Option<String>, Error> {
        if let Some(ref key) = self.api_key {
            return Ok(Some(key.clone()));
        }
        if let Some(ref workload) = self.workload_identity {
            return Ok(Some(workload.resolve(&self.http, &self.base_url).await?));
        }
        Ok(None)
    }

    /// The base URL requests go to.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn request_base(&self, request: &HttpRequest) -> &str {
        let money_client_door = request.origin.is_some() && request.path.starts_with("/v1/money/");
        match request.origin {
            // A white-label Auth origin never handles the platform's Data/Realtime/Money calls.
            None => &self.base_url,
            Some(_) if money_client_door => &self.base_url,
            Some(DEFAULT_BASE_URL) if request.effect_ids => &self.base_url,
            Some(origin) => self
                .origins
                .get(origin)
                .map(String::as_str)
                .unwrap_or(origin)
                .trim_end_matches('/'),
        }
    }

    /// A copy of this transport acting for an authenticated end user: sends
    /// this transport's publishable key (`sylphx_pk_…`) as `X-Sylphx-Key` and
    /// `access_token` as `Authorization: Bearer` on end-user protocol doors.
    /// Fails closed when no publishable key is configured or `access_token` is empty.
    pub fn as_user(&self, access_token: impl Into<String>) -> Result<Self, Error> {
        let token = access_token.into();
        if self.publishable_key.is_none() {
            return Err(Error::InvalidArgument(
                "as_user requires a publishable key (`sylphx_pk_...`)".into(),
            ));
        }
        if token.is_empty() {
            return Err(Error::InvalidArgument(
                "as_user requires a non-empty user access token".into(),
            ));
        }
        let mut t = self.clone();
        t.api_key = Some(token);
        Ok(t)
    }

    /// A copy of this transport whose calls share `deadline` (see
    /// [`crate::Client::with_deadline`]).
    pub fn with_deadline(&self, deadline: std::time::Instant) -> Self {
        let mut t = self.clone();
        t.deadline = Some(deadline);
        t
    }
}
fn classify_reqwest_error(e: &reqwest::Error) -> Error {
    let tag = if e.is_timeout() {
        "[timeout]"
    } else if e.is_connect() {
        "[connect]"
    } else if e.is_body() || e.is_decode() {
        "[io]"
    } else {
        "[other]"
    };
    Error::Transport(format!("{tag} {e}"))
}

impl StreamTransport for HttpTransport {
    async fn stream(
        &self,
        request: HttpRequest,
    ) -> Result<ResponseStream<serde_json::Value>, Error> {
        self.stream_with_headers(request, &[]).await
    }

    async fn stream_with_headers(
        &self,
        request: HttpRequest,
        headers: &[(String, String)],
    ) -> Result<ResponseStream<serde_json::Value>, Error> {
        let base = self.request_base(&request);
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let mut rb = self
            .http
            .request(method, format!("{base}{}", request.path))
            .query(&request.query)
            .header("accept", "text/event-stream");
        if let Some(key) = self.resolve_bearer_token().await? {
            rb = rb.bearer_auth(key);
        }
        if let Some(version) = &self.api_version {
            rb = rb.header("sylphx-version", version);
        }
        for (k, v) in &self.default_headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        for (k, v) in headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        let response = rb.send().await.map_err(|e| classify_reqwest_error(&e))?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let problem = response
                .json()
                .await
                .map_err(|e| Error::Decode(e.to_string()))?;
            return Err(Error::from_problem(problem, status, None));
        }
        let chunks = Box::pin(response.bytes_stream());
        Ok(Box::pin(futures_util::stream::try_unfold(
            (chunks, Vec::new()),
            |(mut chunks, mut buffer)| async move {
                loop {
                    if let Some(end) = buffer.windows(2).position(|w| w == b"\n\n") {
                        let frame = buffer.drain(..end + 2).collect::<Vec<_>>();
                        let text = std::str::from_utf8(&frame)
                            .map_err(|e| Error::Decode(e.to_string()))?;
                        let data = text
                            .lines()
                            .filter_map(|line| {
                                line.strip_prefix("data:")
                                    .map(|s| s.strip_prefix(' ').unwrap_or(s))
                            })
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !data.is_empty() {
                            let value = serde_json::from_str(&data)
                                .map_err(|e| Error::Decode(e.to_string()))?;
                            return Ok(Some((value, (chunks, buffer))));
                        }
                        continue;
                    }
                    match chunks.next().await {
                        Some(Ok(chunk)) => buffer.extend_from_slice(&chunk),
                        Some(Err(error)) => return Err(classify_reqwest_error(&error)),
                        None => return Ok(None),
                    }
                }
            },
        )))
    }
}
