use super::{Client, Error, HttpRequest, Transport};
use std::marker::PhantomData;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
/// A long-running operation (spec §3.9); `wait` long-polls `:wait` until done.
pub struct Operation<'a, T, R> {
    client: &'a Client<T>,
    pub operation: crate::common::Operation,
    response: PhantomData<R>,
}

impl<'a, T: Transport, R: DeserializeOwned> Operation<'a, T, R> {
    pub fn new(client: &'a Client<T>, operation: crate::common::Operation) -> Self {
        Self {
            client,
            operation,
            response: PhantomData,
        }
    }

    /// Waits until the operation is done and returns its response.
    pub async fn wait(mut self) -> Result<R, Error> {
        while !self.operation.done {
            self.operation = self
                .client
                .call(HttpRequest {
                    method: "POST",
                    path: format!("/v1/{}:wait", self.operation.name),
                    query: vec![("timeout".into(), "60s".into())],
                    body: Some(serde_json::Value::Object(Default::default())),
                    mutation: false,
                    origin: None,
                    effect_ids: false,
                })
                .await?;
        }
        if let Some(problem) = self.operation.error.take() {
            let status = problem.status.max(0) as u16;
            return Err(Error::from_problem(problem, status, None));
        }
        let mut value = self
            .operation
            .response
            .take()
            .unwrap_or_else(|| serde_json::json!({}));
        if let serde_json::Value::Object(map) = &mut value {
            map.remove("@type");
        }
        serde_json::from_value(value).map_err(|e| Error::Decode(e.to_string()))
    }
}

/// `google.protobuf.Empty`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Empty {}

/// Checks a name against its path pattern (`orgs/*/projects/*`) and returns it.
/// A Resource with several parents (AIP-123) accepts any of `|`-separated
/// patterns (`orgs/*/projects/*/envs/*|orgs/*`).
pub fn path_param(value: &str, pattern: &str, field: &str) -> Result<String, Error> {
    let got: Vec<&str> = value.split('/').collect();
    let ok = pattern.split('|').any(|p| {
        let want: Vec<&str> = p.split('/').collect();
        got.len() == want.len()
            && got
                .iter()
                .zip(&want)
                .all(|(g, w)| if *w == "*" { !g.is_empty() } else { g == w })
    });
    if ok {
        Ok(value.to_string())
    } else {
        Err(Error::InvalidArgument(format!(
            "`{field}` must match {}, got {value:?}",
            pattern.replace('|', " or ")
        )))
    }
}

/// A protocol method's path variable, percent-encoded: one non-empty segment,
/// or with `many` (`**`) several, whose `/` separators are kept.
pub fn protocol_param(value: &str, many: bool, field: &str) -> Result<String, Error> {
    let segments: Vec<&str> = value.split('/').collect();
    if segments.iter().any(|s| s.is_empty()) || (!many && segments.len() > 1) {
        let want = if many {
            "non-empty `/`-separated segments"
        } else {
            "one non-empty segment"
        };
        return Err(Error::InvalidArgument(format!(
            "`{field}` must be {want}, got {value:?}"
        )));
    }
    Ok(segments
        .iter()
        .map(|s| {
            s.bytes()
                .map(|b| match b {
                    b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                        (b as char).to_string()
                    }
                    _ => format!("%{b:02X}"),
                })
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("/"))
}

/// The error of a protocol surface whose body is not RFC 9457 (`{code,
/// error}`, or `{error: {code, message}}`): the registry code follows the
/// HTTP status; the service's own code and message stay in `detail`.
pub(super) fn protocol_problem(
    raw: &serde_json::Value,
    status: u16,
) -> crate::common::ProblemDetails {
    let text =
        |v: Option<&serde_json::Value>| v.and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let (own, message) = match raw.get("error") {
        Some(e) if e.is_object() => {
            // A product-plane envelope names its reason in
            // `error.status.message` (the gRPC Status shape: `code` is the
            // machine code, `message` the customer-safe detail);
            // `error.message` wins when a surface sets it.
            let mut message = text(e.get("message"));
            if message.is_empty() {
                message = text(e.get("status").and_then(|s| s.get("message")));
            }
            (text(e.get("code")), message)
        }
        e => (text(raw.get("code")), text(e)),
    };
    let code = match status {
        400 => "INVALID_FIELD",
        401 => "UNAUTHENTICATED",
        403 => "PERMISSION_DENIED",
        404 => "RESOURCE_NOT_FOUND",
        409 | 412 => "ETAG_MISMATCH",
        429 => "RATE_LIMITED",
        503 => "UNAVAILABLE",
        _ => "INTERNAL",
    };
    let detail = match (own.is_empty(), message.is_empty()) {
        (false, false) => format!("{own}: {message}"),
        (false, true) => own,
        (true, _) => message,
    };
    serde_json::from_value(serde_json::json!({
        "code": code,
        "title": if detail.is_empty() { code.to_string() } else { detail.clone() },
        "detail": detail,
        "status": status,
        "retryable": matches!(status, 429 | 502 | 503 | 504),
    }))
    .unwrap_or_default()
}

/// A request field serialised as the JSON body; an unset message is `{}`.
pub fn body<B: Serialize>(value: &B) -> Result<serde_json::Value, Error> {
    match serde_json::to_value(value).map_err(|e| Error::InvalidArgument(e.to_string()))? {
        serde_json::Value::Null => Ok(serde_json::Value::Object(Default::default())),
        v => Ok(v),
    }
}

/// The whole request as the body (`body: "*"`), without its path fields.
pub fn body_without<B: Serialize>(
    value: &B,
    path_fields: &[&str],
) -> Result<serde_json::Value, Error> {
    let mut v = body(value)?;
    if let serde_json::Value::Object(map) = &mut v {
        for f in path_fields {
            map.remove(*f);
        }
    }
    Ok(v)
}

/// Query parameters; unset (default) values are omitted.
#[derive(Debug, Default)]
pub struct Query(pub Vec<(String, String)>);

impl Query {
    pub fn push<V: QueryValue + ?Sized>(&mut self, key: &str, value: &V) {
        if let Some(v) = value.query_value() {
            self.0.push((key.to_string(), v));
        }
    }
}

/// A value that can travel as one query parameter.
pub trait QueryValue {
    fn query_value(&self) -> Option<String>;
}

impl QueryValue for String {
    fn query_value(&self) -> Option<String> {
        (!self.is_empty()).then(|| self.clone())
    }
}
impl QueryValue for bool {
    fn query_value(&self) -> Option<String> {
        self.then(|| "true".to_string())
    }
}
impl QueryValue for i32 {
    fn query_value(&self) -> Option<String> {
        (*self != 0).then(|| self.to_string())
    }
}
impl QueryValue for u32 {
    fn query_value(&self) -> Option<String> {
        (*self != 0).then(|| self.to_string())
    }
}
impl QueryValue for u64 {
    fn query_value(&self) -> Option<String> {
        (*self != 0).then(|| self.to_string())
    }
}
impl QueryValue for i64 {
    fn query_value(&self) -> Option<String> {
        (*self != 0).then(|| self.to_string())
    }
}
impl<V: QueryValue> QueryValue for Option<V> {
    fn query_value(&self) -> Option<String> {
        self.as_ref().and_then(QueryValue::query_value)
    }
}

/// `skip_serializing_if` for proto3 scalars: the default is not sent.
pub fn is_default<V: Default + PartialEq>(v: &V) -> bool {
    *v == V::default()
}

/// A null ProtoJSON field is unset, just like a missing key.
pub fn null_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// `int64` and `uint64` travel as JSON strings (§3.1); a number is accepted
/// on input.
pub mod int64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer, T: std::fmt::Display>(v: &T, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(v)
    }

    pub fn deserialize<'de, D, T>(d: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: std::str::FromStr + Deserialize<'de> + Default,
        T::Err: std::fmt::Display,
    {
        Ok(super::opt_int64::deserialize(d)?.unwrap_or_default())
    }
}

/// Repeated 64-bit integers as a JSON array of strings. Accept integer
/// elements on input, just as for scalar 64-bit fields.
pub mod vec_int64 {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    struct Wire<T>(T);

    impl<T: std::fmt::Display> Serialize for Wire<T> {
        fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
            super::int64::serialize(&self.0, s)
        }
    }

    impl<'de, T> Deserialize<'de> for Wire<T>
    where
        T: std::str::FromStr + Deserialize<'de>,
        T::Err: std::fmt::Display,
    {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            super::opt_int64::deserialize(d)?
                .map(Self)
                .ok_or_else(|| serde::de::Error::custom("null repeated integer element"))
        }
    }

    pub fn serialize<S: Serializer, T: std::fmt::Display>(
        v: &[T],
        s: S,
    ) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(Wire))
    }

    pub fn deserialize<'de, D, T>(d: D) -> Result<Vec<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: std::str::FromStr + Deserialize<'de>,
        T::Err: std::fmt::Display,
    {
        Ok(super::null_default::<D, Vec<Wire<T>>>(d)?
            .into_iter()
            .map(|v| v.0)
            .collect())
    }
}

/// `optional int64` / `optional uint64` as an optional JSON string.
pub mod opt_int64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer, T: std::fmt::Display>(
        v: &Option<T>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        match v {
            Some(v) => s.collect_str(v),
            None => s.serialize_none(),
        }
    }

    pub fn deserialize<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
    where
        D: Deserializer<'de>,
        T: std::str::FromStr + Deserialize<'de>,
        T::Err: std::fmt::Display,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw<T> {
            S(String),
            N(T),
        }
        match Option::<Raw<T>>::deserialize(d)? {
            Some(Raw::S(s)) => s.parse().map(Some).map_err(serde::de::Error::custom),
            Some(Raw::N(n)) => Ok(Some(n)),
            None => Ok(None),
        }
    }
}

/// The HTTP binding and policy of one method, as data (the generated
/// `methods::METHODS` table).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MethodSpec {
    /// `access.api_keys.revoke`.
    pub id: &'static str,
    /// `GET`, `POST`, `PUT`, `PATCH`, or `DELETE`.
    pub http_method: &'static str,
    /// The `google.api.http` template, e.g. `/v1/{name=orgs/*}:revoke`.
    pub template: &'static str,
    /// `(request field path, segment pattern)` of each path variable; further
    /// accepted patterns follow the template's after `|` (AIP-123).
    pub path_params: &'static [(&'static str, &'static str)],
    /// Request fields sent as query parameters.
    pub query_params: &'static [&'static str],
    /// `None`, `Some("*")`, or the request field sent as the body.
    pub body: Option<&'static str>,
    /// The method returns an Operation (spec §3.9).
    pub long_running: bool,
    pub server_streaming: bool,
    /// `read`, `write`, or `destructive`.
    pub effect: &'static str,
    /// The Access scope the method needs.
    pub permission: &'static str,
    /// A protocol method's default origin (not the Resource API).
    pub origin: Option<&'static str>,
    /// Every call carries `Sylphx-Effect-Id` (`ServiceInfo.effect_ids`).
    pub effect_ids: bool,
}

impl MethodSpec {
    /// Builds the request from wire JSON arguments.
    pub fn request(&self, args: serde_json::Value) -> Result<HttpRequest, Error> {
        let serde_json::Value::Object(args) = args else {
            return Err(Error::InvalidArgument(format!(
                "{}: arguments must be a JSON object",
                self.id
            )));
        };
        let mut path = self.template.to_string();
        for (field, pattern) in self.path_params {
            let value = lookup(&args, field)
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let value = match self.origin {
                Some(_) => protocol_param(value, *pattern == "**", field)?,
                None => path_param(value, pattern, field)?,
            };
            let primary = pattern.split('|').next().unwrap_or_default();
            let var = if primary == "*" {
                format!("{{{field}}}")
            } else {
                format!("{{{field}={primary}}}")
            };
            path = path.replace(&var, &value);
        }
        let mut query = Vec::new();
        for q in self.query_params {
            match args.get(*q) {
                None | Some(serde_json::Value::Null) => {}
                Some(serde_json::Value::String(s)) if s.is_empty() => {}
                Some(serde_json::Value::Bool(false)) => {}
                Some(serde_json::Value::String(s)) => query.push((q.to_string(), s.clone())),
                Some(serde_json::Value::Number(n)) if n.as_f64() != Some(0.0) => {
                    query.push((q.to_string(), n.to_string()))
                }
                Some(serde_json::Value::Number(_)) => {}
                Some(serde_json::Value::Bool(true)) => query.push((q.to_string(), "true".into())),
                Some(other) => {
                    return Err(Error::InvalidArgument(format!(
                        "{}: query parameter `{q}` must be a scalar, got {other}",
                        self.id
                    )));
                }
            }
        }
        let body = match self.body {
            None => None,
            Some("*") => {
                let mut map = args.clone();
                for (field, _) in self.path_params {
                    map.remove(field.split('.').next().unwrap_or_default());
                }
                Some(serde_json::Value::Object(map))
            }
            Some(field) => Some(
                args.get(field)
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({})),
            ),
        };
        Ok(HttpRequest {
            method: self.http_method,
            path,
            query,
            body,
            mutation: self.http_method != "GET",
            origin: self.origin,
            effect_ids: self.effect_ids,
        })
    }
}

fn lookup<'v>(
    args: &'v serde_json::Map<String, serde_json::Value>,
    path: &str,
) -> Option<&'v serde_json::Value> {
    let mut parts = path.split('.');
    let mut cur = args.get(parts.next()?)?;
    for p in parts {
        cur = cur.get(p)?;
    }
    Some(cur)
}
