use super::super::{HttpResponse, Transport};
use super::{classify_reqwest_error, delay, retry, Error, HttpRequest, HttpTransport};

impl HttpTransport {
    fn prepare(
        &self,
        request: &HttpRequest,
        bearer: Option<&str>,
        effect_id: Option<&str>,
        extra: &[(String, String)],
    ) -> Result<reqwest::RequestBuilder, Error> {
        let method = reqwest::Method::from_bytes(request.method.as_bytes())
            .map_err(|e| Error::InvalidArgument(e.to_string()))?;
        let base = self.request_base(request);
        let protocol = request.origin.is_some();
        let money_client_door = protocol && request.path.starts_with("/v1/money/");
        let mut rb = self
            .http
            .request(method, format!("{base}{}", request.path))
            .header(reqwest::header::ACCEPT, "application/json");
        if !request.query.is_empty() {
            rb = rb.query(&request.query);
        }
        if let Some(key) = bearer {
            rb = rb.bearer_auth(key);
        }
        if protocol {
            if let Some(pk) = &self.publishable_key {
                if bearer != Some(pk.as_str()) {
                    rb = rb.header("X-Sylphx-Key", pk);
                }
            }
        }
        if let Some(v) = self.api_version.as_ref().filter(|_| !protocol) {
            rb = rb.header("Sylphx-Version", v);
        }
        if let Some(k) = effect_id {
            // The Resource API and Money's browser doors read `Idempotency-Key`
            // (and Money's CORS allow-list excludes `Sylphx-Effect-Id`); Data
            // and every effect-id surface read `Sylphx-Effect-Id`.
            if !protocol || money_client_door {
                rb = rb.header("Idempotency-Key", k);
            }
            if !money_client_door {
                rb = rb.header("Sylphx-Effect-Id", k);
            }
        }
        for (k, v) in &self.default_headers {
            rb = rb.header(k.as_str(), v.as_str());
        }
        for (k, v) in extra.iter().filter(|(k, _)| !retry::identity_header(k)) {
            rb = rb.header(k.as_str(), v.as_str());
        }
        if let Some(body) = &request.body {
            rb = rb.json(body);
        }
        Ok(rb)
    }

    async fn send_once(
        &self,
        mut rb: reqwest::RequestBuilder,
        protocol: bool,
        deadline: Option<std::time::Instant>,
    ) -> Result<(HttpResponse, Option<std::time::Duration>), Error> {
        if let Some(deadline) = deadline {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Err(Error::Transport(
                    "[timeout] deadline exceeded before the request was sent".into(),
                ));
            }
            // Protocol origins omit Resource API headers, not local deadlines.
            // The exchange below bounds headers and body without overriding
            // the HTTP client's independently configured socket timeout.
            if !protocol && (self.timeout.is_some() || self.deadline.is_some()) {
                rb = rb.header("Sylphx-Request-Timeout", left.as_millis().to_string());
            }
        }
        let max_bytes = self.max_response_bytes;
        let send_fut = rb.send();
        let response = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline.into(), send_fut)
                .await
                .map_err(|_| Error::Transport("[timeout] request deadline exceeded".into()))?
                .map_err(|e| classify_reqwest_error(&e))?,
            None => send_fut.await.map_err(|e| classify_reqwest_error(&e))?,
        };
        let status = response.status().as_u16();
        let header = |name: &str| response.headers().get(name).and_then(|v| v.to_str().ok());
        let request_id = header("sylphx-request-id").map(str::to_owned);
        let retry_after = header("retry-after").and_then(delay::parse);
        let read_body = read_bounded_body(response, max_bytes);
        let body_res = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline.into(), read_body)
                .await
                .map_err(|_| Error::Transport("[timeout] response body deadline exceeded".into()))
                .and_then(|r| r),
            None => read_body.await,
        };
        let body = match body_res {
            Ok(bytes) => bytes,
            // Preserve the received non-2xx HTTP status when an error body stalls
            // or disconnects before finishing, so callers still see the status code.
            Err(Error::Transport(_)) if status >= 400 => Vec::new(),
            Err(err) => return Err(err),
        };
        Ok((
            HttpResponse {
                status,
                request_id,
                body,
            },
            retry_after,
        ))
    }
}

impl Transport for HttpTransport {
    async fn send(&self, request: HttpRequest) -> Result<HttpResponse, Error> {
        self.send_with_headers(request, &[]).await
    }

    async fn send_with_idempotency_key(
        &self,
        request: HttpRequest,
        key: &str,
    ) -> Result<HttpResponse, Error> {
        self.send_with_headers(request, &[("Idempotency-Key".into(), key.into())])
            .await
    }
}

impl HttpTransport {
    /// Sends `request` with extra request headers (`If-Match`, or an
    /// `Idempotency-Key` the caller derived, which replaces the generated
    /// UUIDv7 and is reused across this call's retries).
    pub async fn send_with_headers(
        &self,
        request: HttpRequest,
        headers: &[(String, String)],
    ) -> Result<HttpResponse, Error> {
        self.send_with_headers_meta(request, headers)
            .await
            .map(|(r, _)| r)
    }

    /// Like [`Self::send_with_headers`], also returning the parsed `Retry-After`
    /// duration when the server sent a `Retry-After` header.
    pub async fn send_with_headers_meta(
        &self,
        request: HttpRequest,
        headers: &[(String, String)],
    ) -> Result<(HttpResponse, Option<std::time::Duration>), Error> {
        // One key per logical call, reused across its retries (§3.6): every
        // mutation, and every call of an effect-id surface.
        let key = retry::identity(headers, &request)?;
        let money_client_door = request.origin.is_some() && request.path.starts_with("/v1/money/");
        // A protocol mutation without effect ids is not resent after an
        // ambiguous result unless it carries an `Idempotency-Key` (Money's
        // `/v1/money/` doors). An explicit pre-effect Access rejection is safe.
        let resend = !(request.mutation
            && request.origin.is_some()
            && !request.effect_ids
            && !money_client_door);
        // The shared deadline never widens a shorter per-call timeout:
        // whichever ends first bounds the call and its retries.
        let deadline = match (self.deadline, self.timeout) {
            (Some(d), Some(t)) => Some(d.min(std::time::Instant::now() + t)),
            (Some(d), None) => Some(d),
            (None, Some(t)) => Some(std::time::Instant::now() + t),
            // The reqwest client bounds each socket exchange. Only an
            // explicitly configured deadline bounds the whole logical call,
            // which can observe a long-running accepted effect many times.
            (None, None) => None,
        };
        // Prepare once: retries share immutable JSON bytes, URL and replay identity.
        let bearer = self.resolve_bearer_token().await?;
        let prepared = self.prepare(&request, bearer.as_deref(), key.as_deref(), headers)?;
        let mut attempt = 0u32;
        loop {
            let rb = prepared.try_clone().ok_or_else(|| {
                Error::InvalidArgument("Invalid or non-replayable HTTP request".into())
            })?;
            let result = self.send_once(rb, request.origin.is_some(), deadline).await;
            let pending = resend
                && self.observe_in_progress
                && result.as_ref().is_ok_and(|(r, _)| retry::in_progress(r));
            let wait = if pending {
                result
                    .as_ref()
                    .ok()
                    .and_then(|(_, after)| *after)
                    .unwrap_or(std::time::Duration::from_secs(1))
            } else {
                if attempt >= self.max_retries {
                    return result;
                }
                match &result {
                    Ok((r, after)) if retry::retryable_status(r, resend) => {
                        after.unwrap_or_else(|| retry::backoff(attempt))
                    }
                    Err(Error::Transport(_)) if resend => retry::backoff(attempt),
                    _ => return result,
                }
            };
            if !retry::wait(wait, deadline).await {
                return result;
            }
            if pending {
                continue;
            }
            attempt += 1;
        }
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    max_bytes: Option<usize>,
) -> Result<Vec<u8>, Error> {
    let Some(limit) = max_bytes else {
        return response
            .bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| classify_reqwest_error(&e));
    };
    let mut out = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| classify_reqwest_error(&e))?
    {
        if out.len().saturating_add(chunk.len()) > limit {
            return Err(Error::Decode(format!(
                "response body exceeded max_response_bytes ({limit})"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}
