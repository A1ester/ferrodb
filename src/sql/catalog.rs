//! Persistent table metadata and typed row encoding.
use anyhow::{bail, ensure, Context, Result};
use bincode::Options;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use super::lexer::Token;
use crate::storage::{BufferPool, PageId};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub(super) enum Kind {
    Int,
    Float,
    Text,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Int => "INT",
            Self::Float => "FLOAT",
            Self::Text => "TEXT",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Scalar {
    Int(i64),
    Float(f64),
    Text(String),
    Null,
}

impl Scalar {
    pub(super) fn kind(&self) -> Option<Kind> {
        match self {
            Self::Null => None,
            Self::Int(_) => Some(Kind::Int),
            Self::Float(_) => Some(Kind::Float),
            Self::Text(_) => Some(Kind::Text),
        }
    }

    pub(super) fn checked(self, column: &Column) -> Result<Self> {
        ensure!(
            self != Self::Null || !(column.primary || column.not_null),
            "NOT NULL constraint failed: {}",
            column.name
        );
        self.coerce(column)
    }

    pub(super) fn coerce(self, column: &Column) -> Result<Self> {
        match (column.kind, self) {
            (_, Self::Null) => Ok(Self::Null),
            (Kind::Int, value @ Self::Int(_)) | (Kind::Text, value @ Self::Text(_)) => Ok(value),
            (Kind::Float, Self::Int(value)) => Ok(Self::Float(value as f64)),
            (Kind::Float, Self::Float(value)) if value.is_finite() => Ok(Self::Float(value)),
            _ => bail!("expected {} for column {}", column.kind.name(), column.name),
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Int(n) => Value::from(*n),
            Self::Float(n) => Value::from(*n),
            Self::Text(t) => Value::from(t.as_str()),
        }
    }

    //Both operands were checked against the same column when binding or
    //decoding. Floating-point values are finite, including signed zero.
    pub(super) fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Null, Self::Null) => Ordering::Equal,
            (Self::Null, _) => Ordering::Less,
            (_, Self::Null) => Ordering::Greater,
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b).expect("finite FLOAT values"),
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
            _ => unreachable!("mismatched column types"),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Column {
    pub name: String,
    pub kind: Kind,
    pub primary: bool,
    pub not_null: bool,
}

pub(super) fn primary_key(columns: &[Column]) -> Result<usize> {
    let mut names = HashSet::new();
    let mut key = None;
    for (index, col) in columns.iter().enumerate() {
        ensure!(
            names.insert(col.name.to_ascii_lowercase()),
            "duplicate column: {}",
            col.name
        );
        if col.primary {
            ensure!(col.kind == Kind::Int, "PRIMARY KEY must have type INT");
            ensure!(key.is_none(), "only one PRIMARY KEY is allowed");
            key = Some(index);
        }
    }
    key.context("table requires an INT PRIMARY KEY")
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    pub key: usize,
    pub order: usize,
    pub root: PageId,
    pub rows: usize,
    pub indexes: Vec<Index>,
    pub rules: Rules,
    #[serde(with = "super::statistics::shared")]
    pub stats: Option<std::sync::Arc<super::statistics::TableStats>>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub(super) struct Rules {
    pub defaults: BTreeMap<String, Scalar>,
    pub checks: Vec<Vec<Token>>,
    pub foreign: Vec<ForeignKey>,
    //The boolean protects UNIQUE constraints from standalone DROP INDEX.
    pub unique: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct ForeignKey {
    pub columns: Vec<String>,
    pub parent: String,
    pub targets: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Index {
    pub name: String,
    pub columns: Vec<usize>,
    pub root: PageId,
}

pub(super) type Row = Vec<Scalar>;

impl Table {
    pub fn unique(&self, name: &str) -> bool {
        self.rules.unique.contains_key(&name.to_ascii_lowercase())
    }
    pub fn check_predicates(&self, row: &[Scalar]) -> Result<()> {
        if self.rules.checks.is_empty() {
            return Ok(());
        }
        let names = self
            .columns
            .iter()
            .map(|c| c.name.clone())
            .collect::<Vec<_>>();
        for expr in &self.rules.checks {
            ensure!(
                super::expr::check(expr, &names, row)?,
                "CHECK constraint failed: {}",
                self.name
            );
        }
        Ok(())
    }
    pub fn index(&self, column: &str) -> Result<usize> {
        let column = if let Some((qualifier, name)) = column.split_once('.') {
            ensure!(
                qualifier.eq_ignore_ascii_case(&self.name),
                "unknown table: {qualifier}"
            );
            name
        } else {
            column
        };
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(column))
            .with_context(|| format!("unknown column {column} in {}", self.name))
    }

    pub fn check_row(&self, values: Row) -> Result<Row> {
        ensure!(
            values.len() == self.columns.len(),
            "expected {} values for {}, received {}",
            self.columns.len(),
            self.name,
            values.len()
        );
        values
            .into_iter()
            .zip(&self.columns)
            .map(|(v, c)| v.checked(c))
            .collect()
    }

    pub fn row_key(&self, row: &[Scalar]) -> Result<i64> {
        match row.get(self.key) {
            Some(Scalar::Int(k)) => Ok(*k),
            _ => bail!("invalid primary key in {}", self.name),
        }
    }

    pub fn decode(&self, key: i64, bytes: &[u8]) -> Result<Row> {
        let values: Row = decode(version(bytes)?.1).context("invalid row encoding")?;
        ensure!(
            values.len() == self.columns.len() && self.row_key(&values)? == key,
            "damaged row for key {key}"
        );
        for (item, column) in values.iter().zip(&self.columns) {
            let valid = match (item, column.kind) {
                (Scalar::Null, _) => !column.not_null && !column.primary,
                (Scalar::Int(_), Kind::Int) | (Scalar::Text(_), Kind::Text) => true,
                (Scalar::Float(n), Kind::Float) => n.is_finite(),
                _ => false,
            };
            ensure!(
                valid,
                "invalid value in column {} for key {key}",
                column.name
            );
        }
        Ok(values)
    }
}

//Immutable row versions. A newer page generation closes the preceding
//interval in the commit directory without changing a reader's pinned bytes.
pub(super) fn version(bytes: &[u8]) -> Result<(u64, &[u8])> {
    let Some(header) = bytes.strip_prefix(b"\xffR4") else {
        return Ok((0, bytes));
    };
    ensure!(header.len() >= 16, "short row version");
    let xmin = u64::from_le_bytes(header[..8].try_into()?);
    let xmax = u64::from_le_bytes(header[8..16].try_into()?);
    ensure!(xmin > 0 && xmax == 0, "invalid live version");
    Ok((xmin, &header[16..]))
}

pub(super) fn record(row: &Row, xmin: u64) -> Result<Vec<u8>> {
    let mut bytes = b"\xffR4".to_vec();
    bytes.extend(xmin.to_le_bytes());
    bytes.extend(0u64.to_le_bytes());
    bytes.extend(encode(row)?);
    Ok(bytes)
}

pub(super) fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>> {
    Ok(bincode::DefaultOptions::new().serialize(value)?)
}

fn decode<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(bincode::DefaultOptions::new()
        .with_limit(bytes.len() as u64)
        .reject_trailing_bytes()
        .deserialize(bytes)?)
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Catalog(pub BTreeMap<String, Table>, pub u64);

//0xff cannot start a bincode varint map length. Row tags 0..=2 are unchanged.
const SIGNATURE: &[u8] = b"\xffFCT7";

//Both v0.5 and v0.6 ended the table descriptor with the constraint set.
//Bincode's tuple encoding concatenates fields without extra delimiters.
#[derive(Deserialize)]
struct V5Table(V4Table, Rules);

//Prior catalogs stored secondary trees but no constraint descriptor.
#[derive(Deserialize)]
struct V4Table {
    name: String,
    columns: Vec<Column>,
    key: usize,
    order: usize,
    root: PageId,
    rows: usize,
    indexes: Vec<Index>,
}
impl From<V4Table> for Table {
    fn from(t: V4Table) -> Self {
        Self {
            name: t.name,
            columns: t.columns,
            key: t.key,
            order: t.order,
            root: t.root,
            rows: t.rows,
            indexes: t.indexes,
            stats: None,
            rules: Rules::default(),
        }
    }
}

#[derive(Deserialize)]
struct OldColumn {
    name: String,
    kind: Kind,
    primary: bool,
}
#[derive(Deserialize)]
struct OldTable {
    name: String,
    columns: Vec<OldColumn>,
    key: usize,
    order: usize,
    root: PageId,
    rows: usize,
}

impl Catalog {
    pub fn bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = SIGNATURE.to_vec();
        bytes.extend(encode(self)?);
        Ok(bytes)
    }

    fn from_legacy(bytes: &[u8]) -> Result<Self> {
        let tables: BTreeMap<String, OldTable> = decode(bytes).context("invalid legacy catalog")?;
        Ok(Self(
            tables
                .into_iter()
                .map(|(id, t)| {
                    (
                        id,
                        Table {
                            name: t.name,
                            columns: t
                                .columns
                                .into_iter()
                                .map(|c| Column {
                                    name: c.name,
                                    kind: c.kind,
                                    primary: c.primary,
                                    not_null: c.primary,
                                })
                                .collect(),
                            key: t.key,
                            order: t.order,
                            root: t.root,
                            rows: t.rows,
                            indexes: vec![],
                            stats: None,
                            rules: Rules::default(),
                        },
                    )
                })
                .collect(),
            0,
        ))
    }

    pub fn load(pool: &mut BufferPool) -> Result<Self> {
        let bytes = pool.load_catalog()?;
        if bytes.is_empty() {
            return Ok(Self::default());
        }
        let catalog: Self = match bytes.strip_prefix(SIGNATURE) {
            Some(data) => decode(data).context("invalid catalog encoding")?,
            None if bytes.starts_with(b"\xffFCT5") => {
                let (tables, last): (BTreeMap<String, V5Table>, u64) = decode(&bytes[5..])?;
                Self(
                    tables
                        .into_iter()
                        .map(|(name, V5Table(old, rules))| {
                            (
                                name,
                                Table {
                                    rules,
                                    ..Table::from(old)
                                },
                            )
                        })
                        .collect(),
                    last,
                )
            }
            None if bytes.starts_with(b"\xffFCT3") || bytes.starts_with(b"\xffFCT4") => {
                let (tables, last): (BTreeMap<String, V4Table>, u64) = if bytes[4] == b'4' {
                    decode(&bytes[5..])?
                } else {
                    (decode(&bytes[5..])?, 0)
                };
                Self(
                    tables
                        .into_iter()
                        .map(|(name, old)| (name, old.into()))
                        .collect(),
                    last,
                )
            }
            None => Self::from_legacy(&bytes)?,
        };
        let mut names = HashSet::new();
        let mut roots = HashSet::new();
        for (name, table) in &catalog.0 {
            ensure!(
                name == &table.name.to_ascii_lowercase()
                    && table.key == primary_key(&table.columns)?
                    && table.columns[table.key].not_null
                    && table.root.0 != 0
                    && roots.insert(table.root.0)
                    && (4..=128).contains(&table.order),
                "invalid metadata for {name}"
            );
            if let Some(stats) = &table.stats {
                stats.validate(table)?;
            }
            for index in &table.indexes {
                let mut seen = HashSet::new();
                ensure!(
                    names.insert(index.name.to_ascii_lowercase())
                        && index.root.0 != 0
                        && roots.insert(index.root.0)
                        && !index.columns.is_empty()
                        && index
                            .columns
                            .iter()
                            .all(|&c| c < table.columns.len() && seen.insert(c)),
                    "invalid index metadata for {}",
                    index.name
                );
            }
        }
        catalog.validate_rules()?;
        Ok(catalog)
    }

    pub fn get_mut(&mut self, name: &str) -> Result<&mut Table> {
        self.0
            .get_mut(&name.to_ascii_lowercase())
            .with_context(|| format!("unknown table: {name}"))
    }

    pub fn get(&self, name: &str) -> Result<&Table> {
        self.0
            .get(&name.to_ascii_lowercase())
            .with_context(|| format!("unknown table: {name}"))
    }
}
