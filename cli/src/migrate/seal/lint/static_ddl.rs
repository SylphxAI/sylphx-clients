//! Narrow static PostgreSQL forms; PostgreSQL validates expressions and types.
use super::super::sql::{self, Kind, Token};
use super::{col_id, object, skip, split_outer, starts, Tokens, LEDGER_NAMES};

pub(super) fn name<'t, 'a>(t: &'t Tokens<'a>) -> Option<&'t Tokens<'a>> {
    if !col_id(t.first()?) {
        return None;
    }
    let (parts, tail) = object(t)?;
    (parts.len() <= 2 && parts.iter().all(|p| !p.is_empty())).then_some(tail)
}

pub(super) fn group<'t, 'a>(t: &'t Tokens<'a>) -> Option<(&'t Tokens<'a>, &'t Tokens<'a>)> {
    if !starts(t, &["("]) {
        return None;
    }
    let mut depth = 0;
    for (i, token) in t[1..].iter().enumerate() {
        if token.is("(") {
            depth += 1;
        } else if token.is(")") {
            if depth == 0 {
                return Some((&t[1..i + 1], &t[i + 2..]));
            }
            depth -= 1;
        }
    }
    None
}

fn role_list(tokens: &Tokens<'_>, allow_public: bool) -> bool {
    split_outer(tokens).is_some_and(|parts| {
        !parts.is_empty()
            && parts.into_iter().all(|part| match part {
                [role] if allow_public && role.kind == Kind::Word && role.is("public") => true,
                [role] => {
                    col_id(role)
                        && role
                            .ident()
                            .is_some_and(|name| !name.eq_ignore_ascii_case("public"))
                }
                _ => false,
            })
    })
}

fn qualified_rel(tokens: &Tokens<'_>) -> bool {
    match tokens {
        [name] => col_id(name),
        [schema, dot, name] => col_id(schema) && dot.is(".") && col_id(name),
        _ => false,
    }
}

/// Narrow fail-fast DDL lock/statement timeout guard inside a migration tx.
pub(super) fn set_local_timeout(t: &Tokens<'_>) -> bool {
    let [set, local, param, op, val] = t else {
        return false;
    };
    if !(set.is("set")
        && local.is("local")
        && (param.is("lock_timeout") || param.is("statement_timeout"))
        && (op.is("=") || op.is("to")))
    {
        return false;
    }
    let Some(raw) = body(val) else {
        return false;
    };
    let digits = raw
        .strip_suffix("ms")
        .or_else(|| raw.strip_suffix('s'))
        .unwrap_or("");
    (1..=6).contains(&digits.len())
        && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.parse::<u64>().is_ok_and(|n| n > 0)
}

/// Least-privilege grants on explicit tables, schemas (`USAGE` only), or
/// sequences to literal non-`PUBLIC` roles. `TRUNCATE`, `TRIGGER`, `MAINTAIN`,
/// `CREATE`, `ALL`, and `WITH GRANT OPTION` remain refused.
pub(super) fn table_grant(t: &Tokens<'_>) -> bool {
    let Some(to) = t.iter().rposition(|token| token.is("to")) else {
        return false;
    };
    if !role_list(&t[to + 1..], false) {
        return false;
    }
    let access_and_targets = &t[..to];
    let Some(on) = access_and_targets.iter().position(|token| token.is("on")) else {
        return false;
    };
    let privileges = &access_and_targets[..on];
    let targets = &access_and_targets[on + 1..];
    match targets {
        [kind, rest @ ..] if kind.is("schema") => {
            split_outer(privileges).is_some_and(|parts| {
                !parts.is_empty()
                    && parts
                        .into_iter()
                        .all(|p| matches!(p, [tok] if tok.is("usage")))
            }) && split_outer(rest).is_some_and(|parts| {
                !parts.is_empty() && parts.into_iter().all(|s| matches!(s, [name] if col_id(name)))
            })
        }
        [kind, rest @ ..] if kind.is("sequence") => {
            split_outer(privileges).is_some_and(|parts| {
                !parts.is_empty()
                    && parts.into_iter().all(|p| {
                        matches!(p, [tok] if tok.is("usage") || tok.is("select") || tok.is("update"))
                    })
            }) && split_outer(rest)
                .is_some_and(|parts| !parts.is_empty() && parts.into_iter().all(qualified_rel))
        }
        _ => {
            let tables = skip(targets, &["table"]);
            split_outer(privileges)
                .is_some_and(|parts| !parts.is_empty() && parts.into_iter().all(table_privilege))
                && split_outer(tables)
                    .is_some_and(|parts| !parts.is_empty() && parts.into_iter().all(qualified_rel))
        }
    }
}

/// An explicit overload in a tenant schema, to one literal role. The native
/// writer resolves the signature and checks live ownership, invoker mode, and
/// sealed runtime-role authority before changing its ACL.
pub(crate) fn function_grant(t: &Tokens<'_>) -> Option<FunctionGrant> {
    let [execute, on, function, schema, dot, routine, tail @ .., to, role] = t else {
        return None;
    };
    if !(execute.is("execute")
        && on.is("on")
        && function.is("function")
        && dot.is(".")
        && to.is("to")
        && col_id(schema)
        && col_id(routine)
        && col_id(role))
    {
        return None;
    }
    let schema = schema.ident()?;
    if schema.starts_with("pg_")
        || matches!(
            schema.as_str(),
            "information_schema" | "desk_report" | "_data_migrate"
        )
    {
        return None;
    }
    let role = role.ident()?;
    if role.eq_ignore_ascii_case("public") || role.len() > 63 {
        return None;
    }
    let (types, rest) = group(tail)?;
    if !rest.is_empty()
        || (!types.is_empty()
            && !split_outer(types).is_some_and(|parts| {
                parts.into_iter().all(|ty| {
                    !ty.is_empty()
                        && ty.iter().all(|token| {
                            matches!(token.kind, Kind::Word | Kind::Ident)
                                || [".", "[", "]"].iter().any(|symbol| token.is(symbol))
                        })
                })
            }))
    {
        return None;
    }
    let signature = t[3..t.len() - 2]
        .iter()
        .map(|token| token.text)
        .collect::<Vec<_>>()
        .join(" ");
    Some(FunctionGrant { signature, role })
}

pub(crate) struct FunctionGrant {
    #[allow(dead_code)]
    pub(crate) signature: String,
    pub(crate) role: String,
}

fn table_privilege(tokens: &Tokens<'_>) -> bool {
    let [kind, tail @ ..] = tokens else {
        return false;
    };
    let supports_columns = ["select", "insert", "update", "references"]
        .iter()
        .any(|privilege| kind.is(privilege));
    if tail.is_empty() {
        return supports_columns || kind.is("delete");
    }
    supports_columns
        && group(tail).is_some_and(|(columns, rest)| {
            rest.is_empty()
                && split_outer(columns).is_some_and(|parts| {
                    parts
                        .into_iter()
                        .all(|column| matches!(column, [name] if col_id(name)))
                })
        })
}

pub(super) fn revoke(t: &Tokens<'_>) -> bool {
    let Some(on) = t.iter().position(|t| t.is("on")) else {
        return false;
    };
    let Some(from) = t.iter().rposition(|t| t.is("from")) else {
        return false;
    };
    if from <= on || !role_list(&t[from + 1..], true) {
        return false;
    }
    let targets = &t[on + 1..from];
    let (privileges, targets, function) = match targets {
        [kind, rest @ ..] if kind.is("schema") => (&["create", "usage"][..], rest, false),
        [kind, rest @ ..] if kind.is("sequence") => {
            (&["usage", "select", "update"][..], rest, false)
        }
        [kind, rest @ ..] if kind.is("function") => (&["execute"][..], rest, true),
        _ => (
            &[
                "select",
                "insert",
                "update",
                "delete",
                "truncate",
                "references",
                "trigger",
                "maintain",
            ][..],
            skip(targets, &["table"]),
            false,
        ),
    };
    let access = &t[..on];
    let permitted = starts(access, &["all"]) && skip(&access[1..], &["privileges"]).is_empty()
        || split_outer(access).is_some_and(|parts| {
            parts
                .iter()
                .all(|p| matches!(*p, [token] if privileges.iter().any(|word| token.is(word))))
        });
    permitted
        && split_outer(targets).is_some_and(|parts| {
            parts.into_iter().all(|p| {
                name(p).is_some_and(|tail| {
                    if function {
                        group(tail).is_some_and(|(_, rest)| rest.is_empty())
                    } else {
                        tail.is_empty()
                    }
                })
            })
        })
}

fn body(token: &Token<'_>) -> Option<String> {
    if token.kind != Kind::String {
        return None;
    }
    if token.text.starts_with('$') {
        let end = token.text[1..].find('$')? + 2;
        return Some(token.text[end..token.text.len() - end].into());
    }
    let raw = token
        .text
        .strip_prefix(char::from(39))?
        .strip_suffix(char::from(39))?;
    // Escape and Unicode strings are not supported as executable bodies.
    (!raw.contains(char::from(92))).then(|| raw.replace("''", "'"))
}

pub(super) fn function(t: &Tokens<'_>) -> (bool, bool) {
    // A ledger name inside a string can resolve to an object via regclass.
    let reserved = t.iter().filter_map(body).any(|text| {
        let text = text.to_ascii_lowercase();
        LEDGER_NAMES.iter().any(|n| text.contains(n))
    });
    (function_shape(t), reserved)
}

/// A fresh exact-signature report is never exposed to PUBLIC: the very next
/// statement revokes default EXECUTE, and the migration engine applies both
/// statements in the same transaction. The platform reader independently
/// verifies ownership, path, volatility and effective ACLs before granting it.
pub(super) fn closed_desk_report(t: &Tokens<'_>, revoke: &Tokens<'_>) -> bool {
    let [schema, dot, name, open, close, returns, ty, lang, sql, volatility, security, definer, set, path, eq, catalog, comma, temp, as_kw, text] =
        t
    else {
        return false;
    };
    if !(schema.is("desk_report")
        && dot.is(".")
        && col_id(name)
        && open.is("(")
        && close.is(")")
        && returns.is("returns")
        && ty.is("jsonb")
        && lang.is("language")
        && sql.is("sql")
        && (volatility.is("stable") || volatility.is("immutable"))
        && security.is("security")
        && definer.is("definer")
        && set.is("set")
        && path.is("search_path")
        && eq.is("=")
        && catalog.is("pg_catalog")
        && comma.is(",")
        && temp.is("pg_temp")
        && as_kw.is("as"))
    {
        return false;
    }
    let [r, exec, on, function, r_schema, r_dot, r_name, r_open, r_close, from, public] = revoke
    else {
        return false;
    };
    if !(r.is("revoke")
        && exec.is("execute")
        && on.is("on")
        && function.is("function")
        && r_schema.is("desk_report")
        && r_dot.is(".")
        && r_name.ident() == name.ident()
        && r_open.is("(")
        && r_close.is(")")
        && from.is("from")
        && public.is("public"))
    {
        return false;
    }
    body(text).is_some_and(|source| {
        sql::scan_body(&source).is_ok_and(|statements| {
            matches!(statements.as_slice(), [statement] if starts(&statement.tokens, &["select"])
            && !statement.tokens.iter().any(|token| {
                ["execute", "do", "call", "into"].iter().any(|word| token.is(word))
                    || token.ident().is_some_and(|id| id == "set_config")
            }))
        })
    })
}

fn function_shape(t: &Tokens<'_>) -> bool {
    let Some((_, tail)) = name(t).and_then(group) else {
        return false;
    };
    let Some(i) = tail.iter().position(|t| t.is("returns")) else {
        return false;
    };
    if i != 0 {
        return false;
    }
    let Some(options) = tail.iter().position(|t| {
        [
            "language",
            "as",
            "set",
            "security",
            "immutable",
            "stable",
            "volatile",
            "strict",
        ]
        .iter()
        .any(|w| t.is(w))
    }) else {
        return false;
    };
    if options < 2 {
        return false;
    }
    let mut rest = &tail[options..];
    let (mut language, mut path, mut source) = (false, false, None);
    while let Some(first) = rest.first() {
        rest = match rest {
            [kw, lang, rest @ ..]
                if kw.is("language") && !language && (lang.is("sql") || lang.is("plpgsql")) =>
            {
                language = true;
                rest
            }
            [kw, value, rest @ ..] if kw.is("as") && source.is_none() => {
                source = body(value);
                if source.is_none() {
                    return false;
                }
                rest
            }
            [kw, key, eq, schema, rest @ ..]
                if kw.is("set")
                    && key.is("search_path")
                    && (eq.is("=") || eq.is("to"))
                    && !path
                    && pinned_schema(schema) =>
            {
                let mut rest = rest;
                while let [comma, schema, next @ ..] = rest {
                    if !comma.is(",") || !pinned_schema(schema) {
                        break;
                    }
                    rest = next;
                }
                path = true;
                rest
            }
            [a, b, rest @ ..] if a.is("security") && b.is("invoker") => rest,
            _ if ["immutable", "stable", "volatile", "strict"]
                .iter()
                .any(|w| first.is(w)) =>
            {
                &rest[1..]
            }
            _ => return false,
        };
    }
    language
        && path
        && source.is_some_and(|source| {
            sql::scan_body(&source).is_ok_and(|statements| {
                !statements.is_empty()
                    && statements.iter().all(|s| {
                        s.tokens.iter().enumerate().all(|(idx, t)| {
                            let conflict_do = t.is("do")
                                && idx > 0
                                && s.tokens
                                    .get(idx + 1)
                                    .is_some_and(|n| n.is("nothing") || n.is("update"));
                            !["execute", "call"].iter().any(|w| t.is(w))
                                && (!t.is("do") || conflict_do)
                                && !t.ident().is_some_and(|i| i == "set_config")
                        })
                    })
            })
        })
}

fn pinned_schema(t: &Token<'_>) -> bool {
    col_id(t)
        && t.ident().is_some_and(|name| {
            !name.is_empty()
                && name != "$user"
                && name != "pg_temp"
                && !name.starts_with("pg_temp_")
        })
}

pub(super) fn trigger(t: &Tokens<'_>) -> bool {
    let [trigger, timing, rest @ ..] = t else {
        return false;
    };
    if !col_id(trigger) {
        return false;
    }
    let rest = if timing.is("before") || timing.is("after") {
        rest
    } else if timing.is("instead") && starts(rest, &["of"]) {
        &rest[1..]
    } else {
        return false;
    };
    let Some(on) = rest.iter().position(|t| t.is("on")) else {
        return false;
    };
    let events = rest[..on].split(|t| t.is("or"));
    if !events.into_iter().all(|event| match event {
        [kind] => ["insert", "update", "delete", "truncate"]
            .iter()
            .any(|w| kind.is(w)),
        [update, of, cols @ ..] if update.is("update") && of.is("of") => cols
            .split(|t| t.is(","))
            .all(|c| matches!(c, [col] if col_id(col))),
        _ => false,
    }) {
        return false;
    }
    let Some(mut rest) = name(&rest[on + 1..]) else {
        return false;
    };
    if starts(rest, &["for"]) {
        rest = skip(&rest[1..], &["each"]);
        match rest {
            [mode, next @ ..] if mode.is("row") || mode.is("statement") => rest = next,
            _ => return false,
        }
    }
    if starts(rest, &["when"]) {
        let Some((_, next)) = group(&rest[1..]) else {
            return false;
        };
        rest = next;
    }
    matches!(rest, [exec, kind, target @ ..] if exec.is("execute") && (kind.is("function") || kind.is("procedure")) && name(target).and_then(group).is_some_and(|(_, tail)| tail.is_empty()))
}
