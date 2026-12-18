use super::super::{validate_key, HttpResponse};
use super::{Error, HttpRequest};
use std::borrow::Cow;
use std::time::{Duration, Instant};

pub(super) fn identity_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("idempotency-key") || name.eq_ignore_ascii_case("sylphx-effect-id")
}

pub(super) fn identity<'a>(
    headers: &'a [(String, String)],
    request: &HttpRequest,
) -> Result<Option<Cow<'a, str>>, Error> {
    let mut supplied = None;
    for (name, value) in headers {
        if identity_header(name) {
            validate_key(value)?;
            if supplied.is_some_and(|key| key != value.as_str()) {
                return Err(Error::InvalidArgument("Conflicting replay keys".into()));
            }
            supplied = Some(value.as_str());
        }
    }
    Ok(supplied.map(Cow::Borrowed).or_else(|| {
        (request.effect_ids || request.mutation)
            .then(|| Cow::Owned(uuid::Uuid::now_v7().to_string()))
    }))
}

// Refuse unrepresentable or out-of-budget sleeps without discarding the last response.
pub(super) async fn wait(delay: Duration, deadline: Option<Instant>) -> bool {
    let Some(wake) = Instant::now().checked_add(delay) else {
        return false;
    };
    if deadline.is_some_and(|end| wake >= end) {
        return false;
    }
    tokio::time::sleep_until(wake.into()).await;
    deadline.is_none_or(|end| Instant::now() < end)
}

/// Pending observation of the same accepted effect, separate from the
/// transient-error retry budget. Permanent/unknown outcomes never match.
pub(super) fn in_progress(response: &HttpResponse) -> bool {
    response.status == 409
        && serde_json::from_slice::<serde_json::Value>(&response.body)
            .is_ok_and(|v| v["code"] == "IDEMPOTENCY_IN_PROGRESS" && v["retryable"] == true)
}

/// Access rejected this attempt before any effect. Match only its explicit
/// propagation reason, never an arbitrary 401 or a mention in customer text.
/// The legacy Resource API encoded the reason in one exact detail string.
fn key_not_yet_propagated(response: &HttpResponse) -> bool {
    if response.status != 401 {
        return false;
    }
    let Ok(raw) = serde_json::from_slice::<serde_json::Value>(&response.body) else {
        return false;
    };
    // Contradictory effect evidence cannot authorize resending a mutation.
    if raw.get("effect").is_some_and(|effect| effect != "none") {
        return false;
    }
    let error = raw.get("error").filter(|error| error.is_object());
    if error.is_some_and(|error| error.get("effect").is_some_and(|effect| effect != "none")) {
        return false;
    }
    let code = error.unwrap_or(&raw).get("code").and_then(|v| v.as_str());
    // Keep legacy replies for one release after every platform emitter serves
    // NOT_YET_PROPAGATED; remove the lowercase and exact-detail fallback then.
    matches!(code, Some("NOT_YET_PROPAGATED" | "key_not_yet_propagated"))
        || (error.is_none()
            && code == Some("UNAUTHENTICATED")
            && raw["detail"] == "The key was refused (key_not_yet_propagated).")
}

/// Whether an answer may be retried: explicit Access propagation rejection,
/// 429, 502, 503, 504, or a problem body with `retryable: true` (§3.8).
/// Other authentication failures are terminal even if mislabeled retryable.
pub(super) fn retryable_status(r: &HttpResponse, resend: bool) -> bool {
    match r.status {
        401 => key_not_yet_propagated(r),
        _ if !resend => false,
        429 | 502 | 503 | 504 => true,
        s if s >= 400 => serde_json::from_slice::<serde_json::Value>(&r.body)
            .ok()
            .and_then(|v| v.get("retryable").and_then(|b| b.as_bool()))
            .unwrap_or(false),
        _ => false,
    }
}

/// Exponential backoff with full jitter: uniform in [0, min(8s, 250ms·2^n)].
pub(super) fn backoff(attempt: u32) -> std::time::Duration {
    let cap = 250u64 << attempt.min(5);
    std::time::Duration::from_millis(fastrand::u64(0..=cap))
}
