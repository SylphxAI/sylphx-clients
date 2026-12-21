//! Statement-level static DDL verification and legacy baseline admission.
use std::collections::{BTreeMap, BTreeSet};

use super::{
    allow_destructive, create_sequence, drop_policy, emit, enum_append, fast_default, has, object,
    plain_table, skip, split_outer, starts, static_ddl, transaction, view, Checked, ADD_NOT_NULL,
    COLUMN_TYPE, CONCURRENT, CONSTRAINT, DROP, INDEX, LEDGER_NAMES, LEX, RESERVED, RLS,
    TRANSACTION, UNSUPPORTED,
};
use crate::{
    baseline::Legacy,
    sql::{self, Token},
    Migration,
};

pub(crate) fn check(m: &Migration) -> Checked<'_> {
    let mut out = Checked {
        diagnostics: Vec::new(),
        spans: Vec::new(),
        function_grants: BTreeMap::new(),
        concurrent: false,
        overrides: Vec::new(),
    };
    let statements = match sql::scan(&m.sql) {
        Ok(s) if s.is_empty() => {
            emit(&mut out, m, 1, UNSUPPORTED);
            return out;
        }
        Ok(s) => s,
        Err(line) => {
            emit(&mut out, m, line, LEX);
            // Never let an aborted scan hide a visible ledger reference.
            for (n, text) in m.sql.lines().enumerate() {
                let lower = text.to_ascii_lowercase();
                if LEDGER_NAMES.iter().any(|name| lower.contains(name)) {
                    emit(&mut out, m, n + 1, RESERVED);
                }
            }
            out.diagnostics.sort_by_key(|d| (d.line, d.rule_id));
            return out;
        }
    };
    let mut fresh = BTreeSet::new();
    let mut fresh_indexes = BTreeSet::new();
    let mut tenant = BTreeMap::new();
    for (i, s) in statements.iter().enumerate() {
        let t = &s.tokens[..];
        let mut rules = Vec::new();
        let mut destructive = false;
        let word = |w| starts(t, &[w]);
        if t.iter()
            .filter_map(Token::ident)
            .any(|i| LEDGER_NAMES.contains(&i.as_str()))
        {
            rules.push(RESERVED);
        }
        let create_index = word("create")
            && (starts(t, &["create", "index"]) || starts(t, &["create", "unique", "index"]));
        let drop_index = starts(t, &["drop", "index"]);
        if create_index || drop_index {
            let rest = if starts(t, &["create", "unique", "index"]) {
                &t[3..]
            } else {
                &t[2..]
            };
            let concurrently = starts(rest, &["concurrently"]);
            let rest = skip(
                skip(rest, &["concurrently"]),
                if create_index {
                    &["if", "not", "exists"]
                } else {
                    &["if", "exists"]
                },
            );
            let mut safe_fresh = false;
            if create_index {
                let (index, tail) = if starts(rest, &["on"]) {
                    (None, rest)
                } else if let Some((index, tail)) = object(rest) {
                    (Some(index), tail)
                } else {
                    (None, &rest[..0])
                };
                if let Some((table, _)) = starts(tail, &["on"])
                    .then(|| object(skip(&tail[1..], &["only"])))
                    .flatten()
                {
                    safe_fresh = fresh.contains(&table);
                    if safe_fresh {
                        if let Some(mut index) = index {
                            if index.len() == 1 && table.len() == 2 {
                                index.insert(0, table[0].clone());
                            }
                            fresh_indexes.insert(index);
                        }
                    }
                }
                // IF NOT EXISTS does not prove that the named existing index
                // is valid or matches this definition after interruption.
                if concurrently && has(t, &["if", "not", "exists"]) {
                    rules.push(CONCURRENT);
                }
            } else if let Some((index, tail)) = object(rest) {
                safe_fresh = (tail.is_empty() || starts(tail, &["restrict"]))
                    && fresh_indexes.remove(&index);
            }
            if concurrently {
                out.concurrent = true;
                if statements.len() != 1 {
                    rules.push(CONCURRENT);
                }
            } else if !safe_fresh {
                rules.push(INDEX);
            }
        } else if starts(t, &["create", "table"]) {
            let guarded = starts(&t[2..], &["if", "not", "exists"]);
            let decl = object(skip(&t[2..], &["if", "not", "exists"]));
            if let Some((table, rest)) = decl.filter(|(_, r)| plain_table(r)) {
                if !guarded && !has(rest, &["partition", "of"]) {
                    fresh.insert(table.clone());
                }
                let tenant_col = rest.windows(2).any(|w| {
                    (w[0].is("(") || w[0].is(","))
                        && w[1].ident().is_some_and(|i| {
                            matches!(i.as_str(), "tenant_id" | "org_id" | "organization_id")
                        })
                });
                if tenant_col
                    || s.comments
                        .iter()
                        .any(|c| c.trim() == "sylphx:tenant-scoped")
                {
                    tenant.insert(table, (s.line, false, false));
                }
            } else {
                rules.push(UNSUPPORTED);
            }
        } else if starts(t, &["alter", "table"]) {
            if let Some((table, rest)) = object(skip(skip(&t[2..], &["if", "exists"]), &["only"])) {
                if let Some(parts) = split_outer(rest) {
                    for a in parts {
                        let action = skip(a, &["alter"]);
                        let action = skip(action, &["column"]);
                        let constraints = [
                            "constraint",
                            "check",
                            "foreign",
                            "primary",
                            "unique",
                            "exclude",
                        ];
                        if starts(a, &["add"]) && constraints.iter().any(|x| starts(&a[1..], &[*x]))
                        {
                            if !has(a, &["not", "valid"]) && !has(a, &["using", "index"]) {
                                rules.push(CONSTRAINT);
                            }
                        } else if starts(a, &["add"]) {
                            if (has(a, &["not", "null"]) || has(a, &["default"]))
                                && !fast_default(a)
                                && !fresh.contains(&table)
                            {
                                rules.push(ADD_NOT_NULL);
                            }
                            if !fresh.contains(&table)
                                && (has(a, &["stored"])
                                    || has(a, &["identity"])
                                    || has(a, &["serial"])
                                    || has(a, &["bigserial"])
                                    || has(a, &["smallserial"]))
                            {
                                rules.push(ADD_NOT_NULL);
                            }
                            if !fresh.contains(&table)
                                && ["unique", "primary", "references", "check"]
                                    .iter()
                                    .any(|w| has(a, &[*w]))
                            {
                                rules.push(CONSTRAINT);
                            }
                        } else if starts(a, &["alter"])
                            && action.len() > 1
                            && (starts(&action[1..], &["type"])
                                || starts(&action[1..], &["set", "data", "type"]))
                        {
                            rules.push(COLUMN_TYPE);
                        } else if starts(a, &["drop"]) {
                            destructive |= !starts(a, &["drop", "constraint"]);
                        } else if starts(a, &["enable", "row", "level", "security"])
                            || starts(a, &["force", "row", "level", "security"])
                        {
                            if let Some(state) = tenant.get_mut(&table) {
                                state.1 |= starts(a, &["enable"]);
                                state.2 |= starts(a, &["force"]);
                            }
                        } else if starts(a, &["validate", "constraint"])
                            || (starts(a, &["alter"])
                                && action.len() > 1
                                && (starts(&action[1..], &["set", "default"])
                                    || starts(&action[1..], &["drop", "default"])
                                    || starts(&action[1..], &["drop", "not", "null"])))
                        {
                            // Supported schema-only constraint/default changes.
                        } else {
                            rules.push(UNSUPPORTED);
                        }
                    }
                } else {
                    rules.push(LEX);
                }
            } else {
                rules.push(UNSUPPORTED);
            }
        } else if starts(t, &["drop", "policy"]) {
            if drop_policy(&t[2..]) {
                destructive = true;
            } else {
                rules.push(UNSUPPORTED);
            }
        } else if starts(t, &["drop", "table"]) || word("truncate") {
            destructive = true;
        } else if transaction(t) {
            rules.push(TRANSACTION);
        } else if starts(t, &["create", "sequence"]) {
            if !create_sequence(&t[2..]) {
                rules.push(UNSUPPORTED);
            }
        } else if word("grant") {
            if let Some(grant) = static_ddl::function_grant(&t[1..]) {
                out.function_grants.insert(s.span.start, grant);
            } else if !static_ddl::table_grant(&t[1..]) {
                rules.push(UNSUPPORTED);
            }
        } else if word("revoke") {
            if !static_ddl::revoke(&t[1..]) {
                rules.push(UNSUPPORTED);
            }
        } else if word("create") && starts(skip(&t[1..], &["or", "replace"]), &["function"]) {
            let (supported, reserved) =
                static_ddl::function(&skip(&t[1..], &["or", "replace"])[1..]);
            let closed_report = starts(t, &["create", "function"])
                && statements
                    .get(i + 1)
                    .is_some_and(|next| static_ddl::closed_desk_report(&t[2..], &next.tokens));
            if !supported && !closed_report {
                rules.push(UNSUPPORTED);
            } else if reserved {
                rules.push(RESERVED);
            }
        } else if let Some(ok) = view::check_create(t) {
            if !ok {
                rules.push(UNSUPPORTED);
            }
        } else if enum_append(t) || static_ddl::set_local_timeout(t) {
            // Extends a catalog enum or bounds lock/statement timeout locally.
        } else if ![
            &["create", "schema"][..],
            &["create", "type"],
            &["create", "policy"],
            &["alter", "policy"],
            &["comment", "on"],
        ]
        .iter()
        .any(|p| starts(t, p))
        {
            rules.push(UNSUPPORTED);
        } else if starts(t, &["create", "schema"]) {
            match skip(&t[2..], &["if", "not", "exists"]) {
                [name] if name.ident().as_deref() == Some("desk_report") => rules.push(("MIG112", "Remove CREATE SCHEMA desk_report (even IF NOT EXISTS); the platform provisions it before migration.")),
                rest if !object(rest).is_some_and(|(_, tail)| tail.is_empty()) => rules.push(UNSUPPORTED),
                _ => (),
            }
        }
        if destructive {
            if let Some(note) = allow_destructive(s) {
                out.overrides.push(note);
            } else {
                rules.push(DROP);
            }
        }
        rules.sort_unstable();
        rules.dedup();
        for rule in rules {
            emit(&mut out, m, s.line, rule);
        }
        out.spans.push(s.span.clone());
    }
    for (line, enable, force) in tenant.into_values() {
        if !enable || !force {
            emit(&mut out, m, line, RLS);
        }
    }
    out.diagnostics.sort_by_key(|d| (d.line, d.rule_id));
    out
}

/// Apply the previously verified source-specific review. Unsupported replay
/// boundaries may be pinned for history adoption, never for pending execution.
pub(crate) fn admitted(m: &Migration, pending: bool) -> Checked<'_> {
    let mut out = check(m);
    if m.legacy != Legacy::Strict {
        out.diagnostics.retain(|d| {
            d.rule_id == RESERVED.0
                || (pending
                    && m.legacy == Legacy::ImportOnly
                    && matches!(d.rule_id, "MIG001" | "MIG107" | "MIG108"))
        });
    }
    if let Some(reason) = m.legacy_destructive_reason.as_deref() {
        out.overrides.push(reason);
    }
    if m.legacy == Legacy::Envelope {
        // The baseline verified literal BEGIN and COMMIT at these positions;
        // the engine transaction replaces both, including the final receipt.
        out.spans.remove(0);
        out.spans.pop();
    }
    out
}
