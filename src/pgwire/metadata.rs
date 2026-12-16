//! Compatibility queries run against the same snapshot as application SQL.
mod catalog;
mod tokens;
use crate::sql::{QueryResult, Session};
use anyhow::{bail, ensure, Result};
use serde_json::{json, Value};
use tokens::{at, fields, is, position, tokens};

const VERSION: &str = "15.0 (FerroDB)";
pub(super) fn normalize(sql: &str) -> Result<String> {
    Ok(tokens(sql)?.join(" "))
}
fn setting(k: &str) -> Result<&'static str> {
    Ok(match k.to_ascii_lowercase().as_str() {
        "server_version" => VERSION,
        "server_version_num" => "150000",
        "server_encoding" | "client_encoding" => "UTF8",
        "transaction_isolation"
        | "default_transaction_isolation"
        | "transaction isolation level" => "repeatable read",
        "search_path" => "public",
        "datestyle" => "ISO, MDY",
        "timezone" | "time zone" => "UTC",
        "standard_conforming_strings" | "integer_datetimes" => "on",
        "transaction_read_only" | "default_transaction_read_only" => "off",
        "max_identifier_length" => "63",
        _ => bail!("unknown setting {k}"),
    })
}

fn scalar(v: &[String], user: &str, db: &str) -> Option<String> {
    let key = at(v, 0).to_ascii_lowercase();
    Some(match key.as_str() {
        "version" => format!(
            "PostgreSQL {VERSION} wire compatibility, FerroDB {}",
            env!("CARGO_PKG_VERSION")
        ),
        "current_database" => db.into(),
        "current_schema" => "public".into(),
        "current_user" | "session_user" | "user" => user.into(),
        _ => return None,
    })
}
fn literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
fn replace_views(v: &mut Vec<String>) -> Vec<String> {
    let mut names = vec![];
    let mut i = 0;
    while i < v.len() {
        let qualified = matches!(
            v[i].to_ascii_lowercase().as_str(),
            "information_schema" | "pg_catalog"
        ) && at(v, i + 1) == ".";
        if qualified {
            v.drain(i..i + 2);
        }
        let name = at(v, i).to_ascii_lowercase();
        if (qualified || name.starts_with("pg_"))
            && catalog::columns(&name).is_some()
            && i > 0
            && (is(&v[i - 1], "from") || is(&v[i - 1], "join"))
            && !names.contains(&name)
        {
            names.push(name);
        }
        i += 1;
    }
    names
}
pub(super) fn query(
    session: &mut Session,
    sql: &str,
    user: &str,
    database: &str,
) -> Result<Option<QueryResult>> {
    let mut v = tokens(sql)?;
    let first = at(&v, 0).to_ascii_uppercase();
    if first == "SET" {
        let k = at(&v, 1).to_ascii_lowercase();
        let value = at(&v, 3).trim_matches('\'').to_ascii_lowercase();
        ensure!(
            v.len() >= 4 && (v[2] == "=" || is(&v[2], "to")),
            "unsupported SET"
        );
        ensure!(
            match k.as_str() {
                "application_name" | "extra_float_digits" | "client_min_messages" => true,
                "client_encoding" => matches!(value.as_str(), "utf8" | "utf-8"),
                "search_path" => value == "public" && v.len() == 4,
                "standard_conforming_strings" => value == "on",
                "timezone" => value == "utc",
                "datestyle" => value.starts_with("iso"),
                _ => false,
            },
            "unsupported SET {k}"
        );
        return Ok(Some(QueryResult {
            kind: "command".into(),
            plan: "SET".into(),
            ..Default::default()
        }));
    }
    if first == "SHOW" && !is(at(&v, 1), "tables") {
        let k = v[1..].join(" ");
        let value = setting(&k)?;
        return Ok(Some(QueryResult {
            kind: "query".into(),
            plan: "SHOW".into(),
            columns: vec![k],
            rows: vec![vec![json!(value)]],
            ..Default::default()
        }));
    }
    if first != "SELECT" {
        return Ok(None);
    }
    let names = replace_views(&mut v);
    let mut changed = !names.is_empty();
    let mut i = 1;
    while i < v.len() {
        let key = v[i].to_ascii_lowercase();
        let call = at(&v, i + 1) == "(" && at(&v, i + 2) == ")";
        if let Some(text) = scalar(&v[i..], user, database).filter(|_| {
            call || matches!(
                key.as_str(),
                "current_user" | "current_schema" | "session_user"
            )
        }) {
            let end = i + if call { 3 } else { 1 };
            let mut replace = vec![literal(&text)];
            if (v[i - 1] == "," || is(&v[i - 1], "select"))
                && (end == v.len() || v[end] == "," || is(&v[end], "from"))
            {
                replace.extend(["AS".into(), key]);
            }
            i += replace.len();
            v.splice(end - if call { 3 } else { 1 }..end, replace);
            changed = true;
        } else if key == "current_setting" && at(&v, i + 1) == "(" && at(&v, i + 3) == ")" {
            let value = setting(v[i + 2].trim_matches('\''))?;
            v.splice(i..i + 4, [literal(value)]);
            changed = true;
            i += 1;
        } else if !names.is_empty()
            && matches!(key.as_str(), "pg_get_userbyid" | "pg_table_is_visible")
            && at(&v, i + 1) == "("
            && at(&v, i + 5) == ")"
            && at(&v, i + 3) == "."
        {
            let value = if key == "pg_get_userbyid" {
                literal(user)
            } else {
                "1=1".into()
            };
            v.splice(i..i + 6, [value]);
            i += 1;
        } else if !names.is_empty()
            && key == "operator"
            && at(&v, i + 1) == "("
            && at(&v, i + 2) == "~"
            && at(&v, i + 3) == ")"
            && is(at(&v, i + 5), "collate")
            && is(at(&v, i + 6), "default")
        {
            //A psql table-name pattern with an optional '*' glob.
            let pattern = v[i + 4]
                .strip_prefix("'^(")
                .and_then(|p| p.strip_suffix(")$'"))
                .unwrap_or("");
            let like = pattern.replace(".*", "%");
            ensure!(
                !like.is_empty()
                    && like
                        .chars()
                        .all(|c| c.is_alphanumeric() || matches!(c, '_' | '%')),
                "unsupported catalog pattern"
            );
            let test = if like.contains('%') {
                ensure!(
                    !like.contains('_'),
                    "mixed wildcard and underscore unsupported"
                );
                format!("LIKE {}", literal(&like))
            } else {
                format!("= {}", literal(&like))
            };
            v.splice(i..i + 7, [test]);
            i += 1;
        } else if !names.is_empty() && key == "!~" && at(&v, i + 1) == "'^pg_toast'" {
            v.splice(i..i + 2, ["NOT LIKE 'pg_toast%'".into()]);
            i += 1;
        } else {
            i += 1;
        }
    }
    if !changed {
        return Ok(None);
    }
    session.with(|db| {
        let schema = db.schema();
        let views = names
            .iter()
            .map(|n| catalog::view(n, &schema, user, database))
            .collect();
        db.virtual_select(&v.join(" "), views).map(Some)
    })
}

type Columns = Vec<(String, u32)>;
fn sources(v: &[String], schema: &Value, names: &[String]) -> Vec<(String, Columns)> {
    let mut sources = vec![];
    for (i, t) in v.iter().enumerate() {
        if !matches!(
            t.to_ascii_lowercase().as_str(),
            "from" | "join" | "update" | "into"
        ) {
            continue;
        }
        let name = at(v, i + 1);
        let alias = match at(v, i + 2).to_ascii_lowercase().as_str() {
            "as" => at(v, i + 3),
            "" | "where" | "join" | "on" | "left" | "inner" | "order" | "group" | "limit"
            | "set" | "(" | "values" => name,
            _ => at(v, i + 2),
        };
        if let Some(view) = names.iter().find(|n| is(n, name)) {
            sources.push((alias.into(), catalog::columns(view).unwrap()));
        } else if let Some(table) = schema
            .as_array()
            .into_iter()
            .flatten()
            .find(|t| is(t["name"].as_str().unwrap_or(""), name))
        {
            let cols = table["columns"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    (
                        c["name"].as_str().unwrap_or("").to_owned(),
                        catalog::oid(c["kind"].as_str().unwrap_or("")),
                    )
                })
                .collect();
            sources.push((alias.into(), cols));
        }
    }
    sources
}
fn column(sources: &[(String, Columns)], name: &str) -> Option<u32> {
    sources
        .iter()
        .flat_map(|(_, c)| c)
        .find(|(n, _)| is(n, name))
        .map(|(_, oid)| *oid)
}
pub(super) fn infer(session: &mut Session, sql: &str, oids: &mut [u32]) -> Result<()> {
    if oids.iter().all(|n| *n != 0) {
        return Ok(());
    }
    let mut v = tokens(sql)?;
    let names = replace_views(&mut v);
    let schema = session.with(|db| Ok(db.schema()))?;
    let sources = sources(&v, &schema, &names);
    let values = position(&v, "values");
    let keys = if values < v.len() && at(&v, 3) == "(" && values > 4 {
        v[4..values - 1]
            .iter()
            .filter(|t| *t != ",")
            .filter_map(|n| column(&sources, n))
            .collect()
    } else {
        sources
            .first()
            .map(|(_, c)| c.iter().map(|(_, oid)| *oid).collect::<Vec<_>>())
            .unwrap_or_default()
    };
    let mut slot = 0;
    for (i, t) in v.iter().enumerate() {
        if i > values {
            if t == "(" {
                slot = 0;
            }
            if t == "," {
                slot += 1;
            }
        }
        let Some(p) = t
            .strip_prefix('$')
            .and_then(|s| s.parse::<usize>().ok())
            .and_then(|n| n.checked_sub(1))
            .and_then(|n| oids.get_mut(n))
        else {
            continue;
        };
        if *p != 0 {
            continue;
        }
        *p = if i > values {
            keys.get(slot).copied()
        } else if i >= 2
            && matches!(
                v[i - 1].as_str(),
                "=" | ">" | "<" | ">=" | "<=" | "!=" | "<>"
            )
        {
            column(&sources, &v[i - 2])
        } else if i > 0 && (is(&v[i - 1], "limit") || is(&v[i - 1], "offset")) {
            Some(20)
        } else {
            None
        }
        .unwrap_or_default();
    }
    Ok(())
}

pub(super) fn describe(session: &mut Session, sql: &str) -> Result<Columns> {
    let mut v = tokens(sql)?;
    let cmd = at(&v, 0).to_ascii_lowercase();
    let mut out = vec![];
    match cmd.as_str() {
        "show" if is(at(&v, 1), "tables") => {
            return Ok(vec![("table".into(), 25), ("rows".into(), 20)])
        }
        "show" => return Ok(vec![(v[1..].join(" "), 25)]),
        "describe" => {
            return Ok(vec![
                ("column".into(), 25),
                ("type".into(), 25),
                ("primary".into(), 16),
                ("not_null".into(), 16),
            ])
        }
        "select" | "with" => {}
        _ => return Ok(out),
    }
    let names = replace_views(&mut v);
    let schema = session.with(|db| Ok(db.schema()))?;
    let sources = sources(&v, &schema, &names);
    let mut start = position(&v, "select").saturating_add(1);
    if is(at(&v, start), "distinct") {
        start += 1;
    }
    let end = position(&v, "from")
        .min(position(&v, "where"))
        .min(position(&v, "limit"));
    if start >= end {
        return Ok(out);
    }
    for f in fields(&v[start..end]) {
        let a = position(f, "as");
        let expr = &f[..a];
        let mut cols = sources.as_slice();
        let mut qualified = None;
        if expr.len() >= 3 && expr[1] == "." {
            qualified = Some(&expr[0]);
            if let Some(src) = sources.iter().find(|(alias, _)| is(alias, &expr[0])) {
                cols = std::slice::from_ref(src);
            }
        }
        let key = at(expr, if qualified.is_some() { 2 } else { 0 });
        if key == "*" {
            for (_, c) in cols {
                out.extend(c.iter().cloned());
            }
            continue;
        }
        let mut name = key.to_owned();
        let ty = match key.to_ascii_lowercase().as_str() {
            "count" => 20,
            "avg" => 701,
            "sum" | "min" | "max" => {
                column(cols, at(expr, expr.len().saturating_sub(2))).unwrap_or(25)
            }
            "case" | "current_database" | "current_schema" | "current_user" | "session_user"
            | "version" | "pg_get_userbyid" | "current_setting" => 25,
            _ if expr.iter().any(|t| t == "||") => 25,
            _ if expr
                .iter()
                .any(|t| matches!(t.as_str(), "+" | "-" | "*" | "/" | "%")) =>
            {
                name = "?column?".into();
                if expr.iter().any(|t| {
                    column(cols, t) == Some(701)
                        || t.parse::<i64>().is_err() && t.parse::<f64>().is_ok()
                }) {
                    701
                } else {
                    20
                }
            }
            _ if key.starts_with('\'') || is(key, "null") => {
                name = "?column?".into();
                25
            }
            _ if key.parse::<i32>().is_ok() => {
                name = "?column?".into();
                23
            }
            _ if key.parse::<i64>().is_ok() => {
                name = "?column?".into();
                20
            }
            _ if key.parse::<f64>().is_ok() => {
                name = "?column?".into();
                701
            }
            _ => column(cols, key).unwrap_or(25),
        };
        if let Some(alias) = f.get(a + 1) {
            name = alias.clone();
        }
        out.push((name, ty));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::{Database, Engine};
    use std::sync::{Arc, Mutex};
    #[test]
    fn virtual_catalog_tracks_private_ddl_and_rollback() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let db = Database::open(temp.path().join("meta.db"), 4, 4)?;
        let engine = Engine::new(Arc::new(Mutex::new(db)));
        let mut writer = engine.session()?;
        let mut reader = engine.session()?;
        writer.execute_batch("BEGIN;CREATE TABLE things(id INT PRIMARY KEY, price FLOAT, title TEXT NOT NULL DEFAULT 'hello'); CREATE INDEX by_price ON things(price)")?;
        let cols="SELECT column_name,data_type,is_nullable,column_default FROM information_schema.columns WHERE table_schema='public' AND table_name='things' ORDER BY ordinal_position";
        let data = query(&mut writer, cols, "me", "catalog")?.unwrap();
        assert_eq!(
            json!(data.rows),
            json!([
                ["id", "bigint", "NO", null],
                ["price", "double precision", "YES", null],
                ["title", "text", "NO", "'hello'"]
            ])
        );
        assert!(query(&mut reader, cols, "me", "catalog")?
            .unwrap()
            .rows
            .is_empty());
        let psql = r#"SELECT n.nspname as "Schema", c.relname as "Name",
            CASE c.relkind WHEN 'r' THEN 'table' WHEN 'v' THEN 'view' END as "Type",
            pg_catalog.pg_get_userbyid(c.relowner) as "Owner"
            FROM pg_catalog.pg_class c LEFT JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
            LEFT JOIN pg_catalog.pg_am am ON am.oid=c.relam
            WHERE c.relkind IN ('r','p','','') AND n.nspname <> 'pg_catalog'
            AND n.nspname !~ '^pg_toast' AND n.nspname <> 'information_schema'
            AND pg_catalog.pg_table_is_visible(c.oid)
            ORDER BY 1,2;"#;
        let result = query(&mut writer, psql, "O'Neil", "catalog")?.unwrap();
        assert_eq!(
            json!(result.rows),
            json!([["public", "things", "table", "O'Neil"]])
        );
        let restricted=psql.replace("ORDER BY 1,2","AND c.relname OPERATOR(pg_catalog.~) '^(other)$' COLLATE pg_catalog.default ORDER BY 1,2");
        assert!(query(&mut writer, &restricted, "me", "catalog")?
            .unwrap()
            .rows
            .is_empty());
        let key="SELECT c.relname,i.indkey FROM pg_class c JOIN pg_index i ON c.oid=i.indexrelid WHERE i.indisprimary=0";
        assert_eq!(
            json!(query(&mut writer, key, "me", "catalog")?.unwrap().rows),
            json!([["by_price", "2"]])
        );
        let mut params = [0, 0, 0];
        infer(
            &mut writer,
            "INSERT INTO public.things(title,price,id) VALUES ($3,$1,$2)",
            &mut params,
        )?;
        assert_eq!(params, [701, 20, 25]);
        assert_eq!(
            describe(
                &mut writer,
                "SELECT price AS p, id FROM public.things WHERE title='public.things'"
            )?,
            [("p".into(), 701), ("id".into(), 20)]
        );
        let math = describe(
            &mut writer,
            "SELECT (id+2)*3, id%3, id/2, title||'!', (price+3)*2 FROM things",
        )?;
        assert_eq!(
            math.iter().map(|c| c.1).collect::<Vec<_>>(),
            [20, 20, 20, 25, 701]
        );
        writer.execute("ROLLBACK")?;
        assert!(query(&mut writer, cols, "me", "catalog")?
            .unwrap()
            .rows
            .is_empty());
        Ok(())
    }
    #[test]
    fn qualification_preserves_literals_and_rejects_invalid_identifiers() -> Result<()> {
        assert_eq!(
            normalize(r#"SELECT "id" FROM "public"."a" WHERE name='public.a' AND val>=-1.1e-3;"#)?,
            "SELECT id FROM a WHERE name = 'public.a' AND val >= - 1.1e-3"
        );
        assert!(normalize(r#"SELECT * FROM "a; DROP TABLE x""#).is_err());
        assert!(tokens("SELECT 1; DROP TABLE x").is_err());
        Ok(())
    }
}
