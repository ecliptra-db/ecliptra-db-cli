//! Engine-agnostic representation of a relational schema.
//!
//! Expressions (types, defaults, constraint and index definitions) are kept as
//! strings *normalized by the database engine itself*. Because both the live and the
//! desired schema are produced by introspecting a real database of the same engine,
//! two semantically equal objects always produce byte-identical strings, which keeps
//! the diff engine simple and free of SQL parsing.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;

/// A set of managed schemas (namespaces).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Database {
    pub schemas: BTreeMap<String, Schema>,
    /// Objects found in the managed schemas that ecliptra does not manage yet
    /// (views, functions, standalone sequences, ...). Reported as warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unmanaged: Vec<String>,
}

impl Database {
    pub fn table(&self, name: &QualifiedName) -> Option<&Table> {
        self.schemas.get(&name.schema)?.tables.get(&name.name)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schema {
    pub name: String,
    pub tables: BTreeMap<String, Table>,
    pub enums: BTreeMap<String, EnumType>,
}

impl Schema {
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into(), ..Default::default() }
    }
}

/// A schema-qualified object name.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct QualifiedName {
    pub schema: String,
    pub name: String,
}

impl QualifiedName {
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self { schema: schema.into(), name: name.into() }
    }
}

impl fmt::Display for QualifiedName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.schema, self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnumType {
    pub name: QualifiedName,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub name: QualifiedName,
    /// Columns in their physical order.
    pub columns: Vec<Column>,
    pub constraints: BTreeMap<String, Constraint>,
    pub indexes: BTreeMap<String, Index>,
}

impl Table {
    pub fn new(name: QualifiedName) -> Self {
        Self { name, columns: Vec::new(), constraints: BTreeMap::new(), indexes: BTreeMap::new() }
    }

    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|c| c.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub name: String,
    /// Engine-normalized type, e.g. `character varying(255)` or `public.status`.
    pub data_type: String,
    pub nullable: bool,
    /// Engine-normalized default expression.
    pub default: Option<String>,
    /// Auto-increment backed by an owned sequence (`serial` in Postgres).
    #[serde(default)]
    pub serial: bool,
    pub identity: Option<Identity>,
    /// Expression of a stored generated column.
    pub generated: Option<String>,
}

impl Column {
    pub fn new(name: impl Into<String>, data_type: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
            default: None,
            serial: false,
            identity: None,
            generated: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Identity {
    Always,
    ByDefault,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ConstraintKind {
    PrimaryKey,
    Unique,
    Check,
    Exclusion,
    ForeignKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constraint {
    pub name: String,
    pub kind: ConstraintKind,
    /// Engine-normalized definition, e.g. `FOREIGN KEY (user_id) REFERENCES public.users(id)`.
    pub definition: String,
    /// Referenced table for foreign keys (used for ordering).
    pub references: Option<QualifiedName>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Index {
    pub name: String,
    /// Engine-normalized, complete `CREATE INDEX` statement.
    pub definition: String,
    /// `false` for an index the engine doesn't use or trust, such as one left behind by a
    /// failed or still running `CREATE INDEX CONCURRENTLY` in Postgres. An invalid index is
    /// never in sync: the plan rebuilds it.
    #[serde(default = "valid_default")]
    pub valid: bool,
}

impl Index {
    /// A valid index.
    pub fn new(name: impl Into<String>, definition: impl Into<String>) -> Self {
        Self { name: name.into(), definition: definition.into(), valid: true }
    }
}

fn valid_default() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexes_serialized_before_validity_existed_load_as_valid() {
        let index: Index = serde_json::from_str(r#"{"name": "i", "definition": "CREATE INDEX i ON t (x)"}"#)
            .expect("old format");
        assert!(index.valid);
    }
}
