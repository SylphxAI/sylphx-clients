//! Validate required request fields after merging file, flags and context.
use super::{get_path, FlagSpec, MethodCmd, Value};

pub const RUNTIME_HANDLE_HINT: &str = "Use the handle returned by `sylphx agents capture-credential` for the same session and turn with --purpose runtime --allowed-tools runtime_api, not the raw credential.";

/// Required flags a request still lacks after `--from-file` and the flags.
/// A partial update leaves unselected resource fields unchanged; request-level
/// preconditions remain required, as do all fields in a full replacement.
pub fn missing_required<'a>(m: &'a MethodCmd, args: &Value) -> Vec<&'a FlagSpec> {
    let mask = m
        .is_update()
        .then(|| args.get("update_mask").and_then(Value::as_str))
        .flatten()
        .filter(|mask| !mask.trim().is_empty());
    let resource_prefix = m.resource_field().map(|field| format!("{field}."));
    m.flags
        .iter()
        .filter(|f| f.required && get_path(args, &f.field).is_none())
        .filter(|f| {
            let Some((mask, field)) = mask.zip(
                resource_prefix
                    .as_deref()
                    .and_then(|prefix| f.field.strip_prefix(prefix)),
            ) else {
                return true;
            };
            mask.split(',').map(str::trim).any(|path| {
                path == "*"
                    || path == field
                    || field
                        .strip_prefix(path)
                        .is_some_and(|rest| rest.starts_with('.'))
                    || path
                        .strip_prefix(field)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
        })
        .collect()
}

pub fn validate_required(
    method: &MethodCmd,
    args: &Value,
    file: Option<&str>,
) -> Result<(), String> {
    let missing = missing_required(method, args);
    if missing.is_empty() {
        return Ok(());
    }
    let mut message = if let Some(path) = file {
        let fields = missing
            .iter()
            .map(|f| format!("{} (or {})", f.field, f.flag))
            .collect::<Vec<_>>();
        format!(
            "--from-file {path}: missing required request fields: {}",
            fields.join(", ")
        )
    } else {
        let flags = missing.iter().map(|f| f.flag.as_str()).collect::<Vec<_>>();
        format!("missing required flags: {}", flags.join(", "))
    };
    if method.method == "agents.agents.run"
        && missing
            .iter()
            .any(|f| f.field == "runtime_credential_handle")
    {
        message.push_str("\nhint: ");
        message.push_str(RUNTIME_HANDLE_HINT);
    }
    Err(message)
}
