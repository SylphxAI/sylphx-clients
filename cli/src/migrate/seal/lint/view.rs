//! Narrow static PostgreSQL CREATE [OR REPLACE] VIEW form with required security options.
use super::super::sql::Kind;
use super::static_ddl::{group, name, trigger};
use super::{col_id, skip, split_outer, starts, Tokens};

/// Only explicit security options in the view header count. PostgreSQL
/// validates the SELECT expressions; the scanner isolates each statement.
pub(super) fn view(t: &Tokens<'_>) -> bool {
    let Some(mut tail) = name(t) else {
        return false;
    };
    if starts(tail, &["("]) {
        let Some((columns, rest)) = group(tail) else {
            return false;
        };
        if !split_outer(columns)
            .is_some_and(|cols| cols.iter().all(|col| matches!(*col, [id] if col_id(id))))
        {
            return false;
        }
        tail = rest;
    }
    let [with, options @ ..] = tail else {
        return false;
    };
    let Some((options, query)) = group(options) else {
        return false;
    };
    if !with.is("with") || !starts(query, &["as", "select"]) || query.len() < 3 {
        return false;
    }
    let (mut invoker, mut barrier) = (false, false);
    options.split(|token| token.is(",")).all(|option| {
        let [key, eq, value] = option else {
            return false;
        };
        let seen = if key.is("security_invoker") {
            &mut invoker
        } else if key.is("security_barrier") {
            &mut barrier
        } else {
            return false;
        };
        if *seen || !eq.is("=") {
            return false;
        }
        *seen = true;
        value.is("true") || value.is("on") || (value.kind == Kind::Number && value.text == "1")
    })
}

/// Dispatch CREATE [OR REPLACE] TRIGGER and VIEW.
pub(super) fn check_create(t: &Tokens<'_>) -> Option<bool> {
    if !starts(t, &["create"]) {
        return None;
    }
    let rest = skip(&t[1..], &["or", "replace"]);
    if starts(rest, &["trigger"]) {
        Some(trigger(&rest[1..]))
    } else if starts(rest, &["view"]) {
        Some(view(&rest[1..]))
    } else {
        None
    }
}
