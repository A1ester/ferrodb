//! Public relations in the active snapshot. Object IDs are local to that
//! snapshot and assigned in the same order across catalog views.
use crate::sql::{Scalar, VirtualRelation};
use serde_json::Value;
use Scalar::{Int as n, Null, Text};

fn t(s: impl Into<String>) -> Scalar {
    Text(s.into())
}
fn ident(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn values(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn ty(kind: &str) -> (i64, &'static str, &'static str) {
    match kind {
        "INT" => (20, "bigint", "int8"),
        "FLOAT" => (701, "double precision", "float8"),
        _ => (25, "text", "text"),
    }
}
pub(super) fn oid(kind: &str) -> u32 {
    ty(kind).0 as u32
}
pub(super) fn columns(name: &str) -> Option<Vec<(String, u32)>> {
    let spec=match name {
        "tables"=>"table_catalog table_schema table_name table_type",
        "columns"=>"table_catalog table_schema table_name column_name ordinal_position# column_default is_nullable data_type udt_catalog udt_schema udt_name",
        "schemata"=>"catalog_name schema_name schema_owner",
        "pg_namespace"=>"oid# nspname nspowner#",
        "pg_database"=>"oid# datname datdba# encoding#",
        "pg_tables"=>"schemaname tablename tableowner tablespace hasindexes#",
        "pg_indexes"=>"schemaname tablename indexname tablespace indexdef",
        "pg_class"=>"oid# relname relnamespace# relkind relowner# reltuples# relnatts# relhasindex# relam# relpersistence",
        "pg_am"=>"oid# amname amtype",
        "pg_attribute"=>"attrelid# attname atttypid# attnum# attnotnull# attisdropped# atttypmod#",
        "pg_index"=>"indexrelid# indrelid# indisunique# indisprimary# indkey",
        "pg_type"=>"oid# typname typnamespace# typlen# typtype",
        _=>return None,
    };
    Some(
        spec.split_whitespace()
            .map(|s| {
                (
                    s.trim_end_matches('#').to_owned(),
                    if s.ends_with('#') { 20 } else { 25 },
                )
            })
            .collect(),
    )
}
pub(super) fn view(name: &str, schema: &Value, user: &str, db: &str) -> VirtualRelation {
    let fields = columns(name)
        .unwrap()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let mut rows = vec![];
    match name {
        "pg_namespace" => rows.push(vec![n(2200), t("public"), n(10)]),
        "pg_database" => rows.push(vec![n(16384), t(db), n(10), n(6)]),
        "pg_am" => {
            rows.push(vec![n(403), t("btree"), t("i")]);
            rows.push(vec![n(16383), t("ferrodb"), t("t")]);
        }
        "pg_type" => {
            for (id, key, size) in [(20, "int8", 8), (25, "text", -1), (701, "float8", 8)] {
                rows.push(vec![n(id), t(key), n(11), n(size), t("b")]);
            }
        }
        "schemata" => rows.push(vec![t(db), t("public"), t(user)]),
        _ => {}
    }
    let mut next = 16385;
    for table in values(schema) {
        let tab = ident(&table["name"]);
        let rel = next;
        next += 1;
        let cols = values(&table["columns"]);
        let count = table["rows"].as_i64().unwrap_or(0);
        match name {
            "tables" => rows.push(vec![t(db), t("public"), t(tab), t("BASE TABLE")]),
            "pg_tables" => rows.push(vec![t("public"), t(tab), t(user), Null, n(1)]),
            "pg_class" => rows.push(vec![
                n(rel),
                t(tab),
                n(2200),
                t("r"),
                n(10),
                n(count),
                n(cols.len() as i64),
                n(1),
                n(16383),
                t("p"),
            ]),
            "columns" | "pg_attribute" => {
                for (i, col) in cols.iter().enumerate() {
                    let key = ident(&col["name"]);
                    let (id, typ, udt) = ty(ident(&col["kind"]));
                    let ordinal = n(i as i64 + 1);
                    let required = col["not_null"] == true || col["primary"] == true;
                    if name == "columns" {
                        let default = table["defaults"]
                            .get(key.to_ascii_lowercase())
                            .map(|v| {
                                t(match v {
                                    Value::String(s) => format!("'{}'", s.replace('\'', "''")),
                                    Value::Null => "NULL".into(),
                                    _ => v.to_string(),
                                })
                            })
                            .unwrap_or(Null);
                        rows.push(vec![
                            t(db),
                            t("public"),
                            t(tab),
                            t(key),
                            ordinal,
                            default,
                            t(if required { "NO" } else { "YES" }),
                            t(typ),
                            t(db),
                            t("pg_catalog"),
                            t(udt),
                        ]);
                    } else {
                        rows.push(vec![
                            n(rel),
                            t(key),
                            n(id),
                            ordinal,
                            n(i64::from(required)),
                            n(0),
                            n(-1),
                        ]);
                    }
                }
            }
            _ => {}
        }
        if !matches!(name, "pg_class" | "pg_index" | "pg_indexes") {
            continue;
        }
        let primary = format!("{tab}_pkey");
        for index in std::iter::once(None).chain(values(&table["indexes"]).iter().map(Some)) {
            let unique = index.is_none_or(|i| i["unique"] == true);
            let idx = index.map_or(primary.as_str(), |i| ident(&i["name"]));
            let keys: Vec<_> = match index {
                None => cols
                    .iter()
                    .filter(|c| c["primary"] == true)
                    .map(|c| ident(&c["name"]))
                    .collect(),
                Some(i) => values(&i["columns"]).iter().map(ident).collect(),
            };
            let index_id = n(next);
            next += 1;
            match name {
                "pg_indexes" => {
                    let prefix = if unique { "UNIQUE " } else { "" };
                    let def = format!(
                        "CREATE {prefix}INDEX {idx} ON public.{tab} USING btree ({})",
                        keys.join(", ")
                    );
                    rows.push(vec![t("public"), t(tab), t(idx), Null, t(def)]);
                }
                "pg_class" => rows.push(vec![
                    index_id,
                    t(idx),
                    n(2200),
                    t("i"),
                    n(10),
                    n(count),
                    n(keys.len() as i64),
                    n(0),
                    n(403),
                    t("p"),
                ]),
                "pg_index" => {
                    let positions = keys
                        .iter()
                        .filter_map(|k| {
                            cols.iter()
                                .position(|c| ident(&c["name"]).eq_ignore_ascii_case(k))
                        })
                        .map(|p| (p + 1).to_string())
                        .collect::<Vec<_>>()
                        .join(" ");
                    rows.push(vec![
                        index_id,
                        n(rel),
                        n(i64::from(unique)),
                        n(i64::from(index.is_none())),
                        t(positions),
                    ]);
                }
                _ => {}
            }
        }
    }
    VirtualRelation {
        name: name.into(),
        fields,
        rows,
    }
}
