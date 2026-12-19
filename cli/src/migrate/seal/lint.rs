//! Static policy for the supported Slice 1 PostgreSQL schema subset.
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Range,
};

use serde::Serialize;

use super::{
    baseline::Legacy,
    sql::{self, Kind, Statement, Token},
    Migration,
};

mod static_ddl;
pub(super) use static_ddl::FunctionGrant;

type Tokens<'a> = [Token<'a>];
type Object = Vec<String>;

#[derive(Debug, Serialize)]
pub struct Diagnostic<'a> {
    pub(super) file: &'a str,
    pub(super) line: usize,
    pub(super) rule_id: &'static str,
    pub(super) hint: &'static str,
}

pub(super) struct Checked<'a> {
    pub(super) diagnostics: Vec<Diagnostic<'a>>,
    pub(super) spans: Vec<Range<usize>>,
    pub(super) function_grants: BTreeMap<usize, FunctionGrant>,
    pub(super) concurrent: bool,
    pub(super) overrides: Vec<&'a str>,
}

impl Checked<'_> {
    pub(super) fn require_function_grant_authority(
        &self,
        roles: Option<&super::RuntimeRoles>,
    ) -> Result<(), &'static str> {
        if self.function_grants.is_empty() {
            return Ok(());
        }
        let roles =
            roles.ok_or("function EXECUTE grants require native explicit runtime ACL mode")?;
        if self.concurrent
            || self
                .function_grants
                .values()
                .any(|grant| roles.as_slice().binary_search(&grant.role).is_err())
        {
            return Err("function EXECUTE grants require a transactional migration and an authorized runtime login");
        }
        Ok(())
    }
}

fn emit<'a>(out: &mut Checked<'a>, m: &'a Migration, line: usize, (rule_id, hint): Rule) {
    out.diagnostics.push(Diagnostic {
        file: &m.file,
        line,
        rule_id,
        hint,
    });
}

type Rule = (&'static str, &'static str);
const LEX: Rule = (
    "MIG001",
    "Use supported PostgreSQL quoting, balanced delimiters, and UTF-8 SQL.",
);
const UNSUPPORTED: Rule = (
    "MIG002",
    "Use supported schema DDL only; move data changes and dynamic SQL to an out-of-band job.",
);
const ADD_NOT_NULL: Rule = ("MIG101", "Add a nullable column or use a simple non-NULL literal DEFAULT; backfill separately, then enforce NOT NULL.");
const COLUMN_TYPE: Rule = (
    "MIG102",
    "Add a new typed column, dual-write, backfill separately, then retire the old column.",
);
const CONSTRAINT: Rule = ("MIG103", "Add a CHECK or FOREIGN KEY constraint with NOT VALID, then VALIDATE it in a separate migration.");
const INDEX: Rule = (
    "MIG104",
    "Use CREATE INDEX CONCURRENTLY or DROP INDEX CONCURRENTLY in its own migration file.",
);
const DROP: Rule = ("MIG105", "Use expand/contract, then put '-- sylphx:allow-destructive <ticket>: <reason>' immediately before the reviewed statement.");
const RLS: Rule = ("MIG106", "ENABLE and FORCE ROW LEVEL SECURITY on this tenant table in the same migration, before commit.");
const CONCURRENT: Rule = (
    "MIG107",
    "Put the concurrent index operation alone in a file without BEGIN or COMMIT.",
);
const TRANSACTION: Rule = (
    "MIG108",
    "Remove explicit transaction control; the runner owns transaction and ledger boundaries.",
);
const LEDGER_NAMES: [&str; 4] = [
    "_sylphx_migrations",
    "_sqlx_migrations",
    "__drizzle_migrations",
    "atlas_schema_revisions",
];
const RESERVED: Rule = (
    "MIG109",
    "Do not modify or reference migration ledger objects in migration SQL.",
);

fn starts(t: &Tokens<'_>, words: &[&str]) -> bool {
    t.len() >= words.len() && t.iter().zip(words).all(|(t, w)| t.is(w))
}
fn has(t: &Tokens<'_>, words: &[&str]) -> bool {
    t.windows(words.len()).any(|w| starts(w, words))
}
fn skip<'t, 'a>(t: &'t Tokens<'a>, words: &[&str]) -> &'t Tokens<'a> {
    if starts(t, words) {
        &t[words.len()..]
    } else {
        t
    }
}
fn object<'t, 'a>(t: &'t Tokens<'a>) -> Option<(Object, &'t Tokens<'a>)> {
    let mut parts = vec![t.first()?.ident()?];
    let mut rest = &t[1..];
    while starts(rest, &["."]) {
        parts.push(rest.get(1)?.ident()?);
        rest = &rest[2..];
    }
    // Normalize explicit public with its unqualified spelling. The runner
    // fixes search_path to public; all other schemas must be explicit.
    if parts.len() == 2 && parts[0] == "public" {
        parts.remove(0);
    }
    Some((parts, rest))
}

fn split_outer<'t, 'a>(t: &'t Tokens<'a>) -> Option<Vec<&'t Tokens<'a>>> {
    let (mut depth, mut start) = (0usize, 0);
    let mut parts = Vec::new();
    for (i, token) in t.iter().enumerate() {
        if token.is("(") || token.is("[") {
            depth += 1;
        }
        if token.is(")") || token.is("]") {
            depth = depth.checked_sub(1)?;
        }
        if token.is(",") && depth == 0 {
            parts.push(&t[start..i]);
            start = i + 1;
        }
    }
    if depth != 0 {
        return None;
    }
    parts.push(&t[start..]);
    Some(parts)
}

// Require a column-list CREATE TABLE, not CREATE TABLE AS (which can
// populate the target from SELECT, TABLE, VALUES, or EXECUTE).
fn plain_table(tokens: &Tokens<'_>) -> bool {
    if !starts(tokens, &["("]) {
        return false;
    }
    let mut depth = 0usize;
    for t in tokens {
        if t.is("(") {
            depth += 1;
        } else if t.is(")") {
            let Some(next) = depth.checked_sub(1) else {
                return false;
            };
            depth = next;
        } else if depth == 0 && t.is("as") {
            return false;
        }
    }
    depth == 0
}

fn builtin_type(t: &Tokens<'_>, name: &str) -> Option<usize> {
    if starts(t, &["pg_catalog", ".", name]) {
        Some(3)
    } else if starts(t, &[name]) {
        Some(1)
    } else {
        None
    }
}

// Only match the exact column type, with no array, typmod, domain or
// collation conversion. PostgreSQL still validates the literal itself.
fn default_column_type(t: &Tokens<'_>, name: &str) -> bool {
    let column = skip(
        skip(skip(t, &["add"]), &["column"]),
        &["if", "not", "exists"],
    );
    column.first().and_then(Token::ident).is_some()
        && builtin_type(&column[1..], name).is_some_and(|n| {
            column.len() == n + 1
                || (column.len() == n + 3 && starts(&column[n + 1..], &["not", "null"]))
        })
}

fn fast_default(t: &Tokens<'_>) -> bool {
    let Some(i) = t.iter().position(|t| t.is("default")) else {
        return false;
    };
    let mut rest = &t[i + 1..];
    // PG11+ evaluates nonvolatile defaults once; now() is STABLE, unlike
    // clock_timestamp(). Match only timestamptz -> timestamptz.
    if default_column_type(&t[..i], "timestamptz") {
        let call = skip(rest, &["pg_catalog", "."]);
        if starts(call, &["now", "(", ")"]) {
            return default_suffix(&call[3..]);
        }
    }
    if starts(rest, &["+"]) || starts(rest, &["-"]) {
        rest = &rest[1..];
    }
    let Some(first) = rest.first() else {
        return false;
    };
    if first.kind != Kind::String
        && first.kind != Kind::Number
        && !first.is("true")
        && !first.is("false")
    {
        return false;
    }
    rest = &rest[1..];
    if first.kind == Kind::String && starts(rest, &[":", ":"]) {
        if !default_column_type(&t[..i], "jsonb") {
            return false;
        }
        return builtin_type(&rest[2..], "jsonb").is_some_and(|n| default_suffix(&rest[2 + n..]));
    }
    if first.kind == Kind::Number
        && starts(rest, &["."])
        && rest.get(1).is_some_and(|t| t.kind == Kind::Number)
    {
        rest = &rest[2..];
    }
    default_suffix(rest)
}

fn default_suffix(rest: &Tokens<'_>) -> bool {
    // Other casts, function calls and expressions are deliberately refused.
    rest.is_empty()
        || [
            "not",
            "null",
            "constraint",
            "check",
            "references",
            "unique",
            "primary",
            "collate",
        ]
        .iter()
        .any(|w| starts(rest, &[*w]))
}

pub(super) fn transaction(t: &Tokens<'_>) -> bool {
    [
        "begin",
        "start",
        "commit",
        "end",
        "rollback",
        "abort",
        "savepoint",
        "release",
        "prepare",
    ]
    .iter()
    .any(|w| starts(t, &[w]))
}

fn enum_append(t: &Tokens<'_>) -> bool {
    let Some((_, rest)) = starts(t, &["alter", "type"])
        .then(|| object(&t[2..]))
        .flatten()
    else {
        return false;
    };
    starts(rest, &["add", "value"])
        && matches!(skip(&rest[2..], &["if", "not", "exists"]), [label] if label.kind == Kind::String)
}

fn identifier(t: &Token<'_>) -> bool {
    t.kind == Kind::Word || (t.kind == Kind::Ident && t.text.len() > 2 && !t.text.contains('\0'))
}

fn col_id(t: &Token<'_>) -> bool {
    // PG18 ColId excludes reserved/type keywords; quoted names are never keywords.
    const NON_COL_IDS: &str = "all analyse analyze and any array as asc asymmetric authorization \
        binary both case cast check collate collation column concurrently constraint create cross \
        current_catalog current_date current_role current_schema current_time current_timestamp \
        current_user default deferrable desc distinct do else end except false fetch for foreign \
        freeze from full grant group having ilike in initially inner intersect into is isnull join \
        lateral leading left like limit localtime localtimestamp natural not notnull null offset \
        on only or order outer overlaps placing primary references returning right select \
        session_user similar some symmetric system_user table tablesample then to trailing true \
        union unique user using variadic verbose when where window with";
    identifier(t)
        && (t.kind == Kind::Ident || !NON_COL_IDS.split_ascii_whitespace().any(|w| t.is(w)))
}

// Admit only a new persistent sequence with literal allocator settings.
// Do not admit ALTER/OWNED BY, which can affect existing objects.
fn create_sequence(t: &Tokens<'_>) -> bool {
    let [name, ..] = skip(t, &["if", "not", "exists"]) else {
        return false;
    };
    if !col_id(name) {
        return false;
    }
    let Some((parts, mut tail)) = object(skip(t, &["if", "not", "exists"])) else {
        return false;
    };
    if parts.len() > 2 || parts.iter().any(String::is_empty) {
        return false;
    }
    if let [as_kw, ty, rest @ ..] = tail {
        if as_kw.is("as") {
            if !["smallint", "integer", "bigint"]
                .iter()
                .any(|name| ty.is(name))
            {
                return false;
            }
            tail = rest;
        }
    }
    for option in [&["start", "with"][..], &["cache"]] {
        if starts(tail, option) {
            let Some((value, rest)) = tail[option.len()..].split_first() else {
                return false;
            };
            if value.kind != Kind::Number || !value.text.parse::<i64>().is_ok_and(|n| n > 0) {
                return false;
            }
            tail = rest;
        }
    }
    skip(tail, &["no", "cycle"]).is_empty()
}

fn drop_policy(t: &Tokens<'_>) -> bool {
    let [policy, on, table, tail @ ..] = skip(t, &["if", "exists"]) else {
        return false;
    };
    if !col_id(policy) || !on.is("on") || !col_id(table) {
        return false;
    }
    // Table references allow at most database.schema.table. After a dot,
    // PostgreSQL permits keywords as well as ordinary identifiers.
    let mut tail = tail;
    for _ in 0..2 {
        match tail {
            [dot, name, rest @ ..] if dot.is(".") && identifier(name) => tail = rest,
            _ => break,
        }
    }
    tail.is_empty()
        || matches!(tail, [behavior] if behavior.is("cascade") || behavior.is("restrict"))
}

fn allow_destructive<'a>(s: &Statement<'a>) -> Option<&'a str> {
    let raw = s.comments.last()?.trim();
    let note = raw
        .strip_prefix("sylphx:allow-destructive ")
        .or_else(|| raw.strip_prefix("data-migrate:approve MIG105 "))?
        .trim();
    let (ticket, reason) = note.split_once(':')?;
    let ok = ticket.chars().any(|c| c.is_ascii_digit())
        && ticket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'#');
    (ok && !reason.trim().is_empty()).then_some(note)
}

pub(super) fn check(m: &Migration) -> Checked<'_> {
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
        } else if word("create") && starts(skip(&t[1..], &["or", "replace"]), &["trigger"]) {
            if !static_ddl::trigger(&skip(&t[1..], &["or", "replace"])[1..]) {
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
pub(super) fn admitted(m: &Migration, pending: bool) -> Checked<'_> {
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

#[cfg(test)]
#[path = "lint_tests.rs"]
mod tests;
