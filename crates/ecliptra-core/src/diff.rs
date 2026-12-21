//! Compares two [`Database`] models and produces an ordered list of [`Change`]s.
//!
//! The ordering is engine-independent and dependency-safe:
//!
//! 1. drop foreign keys, indexes and constraints that go away or change
//! 2. create schemas, enum types and enum values
//! 3. create tables (without foreign keys) and alter columns of existing tables
//! 4. add constraints, create indexes, then add foreign keys
//! 5. drop tables, enum types and schemas (destructive)

use crate::error::{Error, Result};
use crate::model::*;
use serde::Serialize;
use std::collections::BTreeMap;

/// A single, atomic schema change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    CreateSchema {
        name: String,
    },
    DropSchema {
        name: String,
    },
    CreateEnum {
        r#enum: EnumType,
    },
    AddEnumValue {
        name: QualifiedName,
        value: String,
        position: EnumPosition,
    },
    DropEnum {
        name: QualifiedName,
    },
    /// Creates a table with its columns and non-foreign-key constraints.
    /// Indexes and foreign keys are emitted as separate changes.
    CreateTable {
        table: Table,
    },
    DropTable {
        name: QualifiedName,
    },
    AddColumn {
        table: QualifiedName,
        column: Column,
    },
    DropColumn {
        table: QualifiedName,
        column: String,
    },
    AlterColumnType {
        table: QualifiedName,
        column: String,
        from: String,
        to: String,
    },
    SetNotNull {
        table: QualifiedName,
        column: String,
    },
    DropNotNull {
        table: QualifiedName,
        column: String,
    },
    SetDefault {
        table: QualifiedName,
        column: String,
        default: String,
    },
    DropDefault {
        table: QualifiedName,
        column: String,
    },
    AddIdentity {
        table: QualifiedName,
        column: String,
        identity: Identity,
    },
    SetIdentity {
        table: QualifiedName,
        column: String,
        identity: Identity,
    },
    DropIdentity {
        table: QualifiedName,
        column: String,
    },
    AddConstraint {
        table: QualifiedName,
        constraint: Constraint,
    },
    DropConstraint {
        table: QualifiedName,
        constraint: Constraint,
    },
    CreateIndex {
        table: QualifiedName,
        index: Index,
    },
    DropIndex {
        table: QualifiedName,
        index: Index,
    },
}

/// Where a new enum value is inserted relative to existing ones.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnumPosition {
    After(String),
    Before(String),
    /// The enum had no values before.
    End,
}

/// Coarse classification of a change, useful for display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Create,
    Alter,
    Drop,
}

impl Change {
    pub fn action(&self) -> Action {
        match self {
            Change::CreateSchema { .. }
            | Change::CreateEnum { .. }
            | Change::CreateTable { .. }
            | Change::AddColumn { .. }
            | Change::AddConstraint { .. }
            | Change::CreateIndex { .. } => Action::Create,
            Change::DropSchema { .. }
            | Change::DropEnum { .. }
            | Change::DropTable { .. }
            | Change::DropColumn { .. }
            | Change::DropConstraint { .. }
            | Change::DropIndex { .. } => Action::Drop,
            _ => Action::Alter,
        }
    }

    /// Destructive changes can lose data and need explicit opt-in.
    pub fn is_destructive(&self) -> bool {
        matches!(
            self,
            Change::DropSchema { .. }
                | Change::DropEnum { .. }
                | Change::DropTable { .. }
                | Change::DropColumn { .. }
        )
    }

    /// Short human readable description.
    pub fn describe(&self) -> String {
        match self {
            Change::CreateSchema { name } => format!("create schema {name}"),
            Change::DropSchema { name } => format!("drop schema {name}"),
            Change::CreateEnum { r#enum } => format!("create enum {}", r#enum.name),
            Change::AddEnumValue { name, value, .. } => format!("add value '{value}' to enum {name}"),
            Change::DropEnum { name } => format!("drop enum {name}"),
            Change::CreateTable { table } => format!("create table {}", table.name),
            Change::DropTable { name } => format!("drop table {name}"),
            Change::AddColumn { table, column } => format!("add column {table}.{}", column.name),
            Change::DropColumn { table, column } => format!("drop column {table}.{column}"),
            Change::AlterColumnType { table, column, from, to } => {
                format!("change type of {table}.{column} from {from} to {to}")
            }
            Change::SetNotNull { table, column } => format!("set {table}.{column} NOT NULL"),
            Change::DropNotNull { table, column } => format!("allow NULL in {table}.{column}"),
            Change::SetDefault { table, column, .. } => format!("set default of {table}.{column}"),
            Change::DropDefault { table, column } => format!("drop default of {table}.{column}"),
            Change::AddIdentity { table, column, .. } => format!("add identity to {table}.{column}"),
            Change::SetIdentity { table, column, .. } => format!("change identity of {table}.{column}"),
            Change::DropIdentity { table, column } => format!("drop identity of {table}.{column}"),
            Change::AddConstraint { table, constraint } => {
                format!("add constraint {} on {table}", constraint.name)
            }
            Change::DropConstraint { table, constraint } => {
                format!("drop constraint {} on {table}", constraint.name)
            }
            Change::CreateIndex { table, index } => format!("create index {} on {table}", index.name),
            Change::DropIndex { table, index } if !index.valid => {
                format!("drop invalid index {} on {table}", index.name)
            }
            Change::DropIndex { table, index } => format!("drop index {} on {table}", index.name),
        }
    }
}

/// Computes the changes needed to turn `current` into `desired`.
pub fn diff(current: &Database, desired: &Database) -> Result<Vec<Change>> {
    let mut d = Differ::default();
    d.run(current, desired);
    if d.unsupported.is_empty() {
        Ok(d.into_changes())
    } else {
        Err(Error::Unsupported(d.unsupported))
    }
}

#[derive(Default)]
struct Differ {
    drop_fks: Vec<Change>,
    drop_indexes: Vec<Change>,
    drop_constraints: Vec<Change>,
    create_schemas: Vec<Change>,
    enums: Vec<Change>,
    create_tables: Vec<Change>,
    columns: Vec<Change>,
    add_constraints: Vec<Change>,
    create_indexes: Vec<Change>,
    add_fks: Vec<Change>,
    drop_tables: Vec<Change>,
    drop_enums: Vec<Change>,
    drop_schemas: Vec<Change>,
    unsupported: Vec<String>,
}

impl Differ {
    fn into_changes(self) -> Vec<Change> {
        [
            self.drop_fks,
            self.drop_indexes,
            self.drop_constraints,
            self.create_schemas,
            self.enums,
            self.create_tables,
            self.columns,
            self.add_constraints,
            self.create_indexes,
            self.add_fks,
            self.drop_tables,
            self.drop_enums,
            self.drop_schemas,
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn run(&mut self, current: &Database, desired: &Database) {
        let empty = Schema::default();
        for name in union_keys(&current.schemas, &desired.schemas) {
            let cur = current.schemas.get(name);
            let des = desired.schemas.get(name);
            if cur.is_none() {
                self.create_schemas.push(Change::CreateSchema { name: name.clone() });
            }
            if des.is_none() {
                self.drop_schemas.push(Change::DropSchema { name: name.clone() });
            }
            self.schema(cur.unwrap_or(&empty), des.unwrap_or(&empty));
        }
    }

    fn schema(&mut self, cur: &Schema, des: &Schema) {
        for name in union_keys(&cur.enums, &des.enums) {
            match (cur.enums.get(name), des.enums.get(name)) {
                (None, Some(e)) => self.enums.push(Change::CreateEnum { r#enum: e.clone() }),
                (Some(e), None) => self.drop_enums.push(Change::DropEnum { name: e.name.clone() }),
                (Some(c), Some(d)) => self.enum_values(c, d),
                (None, None) => unreachable!(),
            }
        }
        for name in union_keys(&cur.tables, &des.tables) {
            match (cur.tables.get(name), des.tables.get(name)) {
                (None, Some(t)) => self.create_table(t),
                (Some(t), None) => self.drop_table(t),
                (Some(c), Some(d)) => self.alter_table(c, d),
                (None, None) => unreachable!(),
            }
        }
    }

    fn enum_values(&mut self, cur: &EnumType, des: &EnumType) {
        // Existing values must keep their relative order: Postgres-style enums can only grow.
        let mut it = des.values.iter();
        let is_subsequence = cur.values.iter().all(|v| it.any(|d| d == v));
        if !is_subsequence {
            self.unsupported.push(format!(
                "enum {}: values can only be added, not removed or reordered (current: {:?}, desired: {:?})",
                cur.name, cur.values, des.values
            ));
            return;
        }
        for (i, value) in des.values.iter().enumerate() {
            if cur.values.contains(value) {
                continue;
            }
            let position = if i > 0 {
                EnumPosition::After(des.values[i - 1].clone())
            } else if let Some(first) = cur.values.first() {
                EnumPosition::Before(first.clone())
            } else {
                EnumPosition::End
            };
            self.enums.push(Change::AddEnumValue { name: des.name.clone(), value: value.clone(), position });
        }
    }

    fn create_table(&mut self, t: &Table) {
        let mut table = t.clone();
        table.indexes.clear();
        table.constraints.retain(|_, c| c.kind != ConstraintKind::ForeignKey);
        self.create_tables.push(Change::CreateTable { table });
        for c in t.constraints.values() {
            if c.kind == ConstraintKind::ForeignKey {
                self.add_fks.push(Change::AddConstraint { table: t.name.clone(), constraint: c.clone() });
            }
        }
        for i in t.indexes.values() {
            self.create_indexes.push(Change::CreateIndex { table: t.name.clone(), index: i.clone() });
        }
    }

    fn drop_table(&mut self, t: &Table) {
        // Drop outgoing FKs explicitly so tables that reference each other can be dropped in any order.
        for c in t.constraints.values() {
            if c.kind == ConstraintKind::ForeignKey {
                self.drop_fks.push(Change::DropConstraint { table: t.name.clone(), constraint: c.clone() });
            }
        }
        self.drop_tables.push(Change::DropTable { name: t.name.clone() });
    }

    fn alter_table(&mut self, cur: &Table, des: &Table) {
        let tn = &cur.name;

        for name in union_keys(&cur.constraints, &des.constraints) {
            let c = cur.constraints.get(name);
            let d = des.constraints.get(name);
            let changed = c.zip(d).is_some_and(|(c, d)| c.definition != d.definition || c.kind != d.kind);
            if let Some(c) = c.filter(|_| d.is_none() || changed) {
                let change = Change::DropConstraint { table: tn.clone(), constraint: c.clone() };
                match c.kind {
                    ConstraintKind::ForeignKey => self.drop_fks.push(change),
                    _ => self.drop_constraints.push(change),
                }
            }
            if let Some(d) = d.filter(|_| c.is_none() || changed) {
                let change = Change::AddConstraint { table: tn.clone(), constraint: d.clone() };
                match d.kind {
                    ConstraintKind::ForeignKey => self.add_fks.push(change),
                    _ => self.add_constraints.push(change),
                }
            }
        }

        for name in union_keys(&cur.indexes, &des.indexes) {
            let c = cur.indexes.get(name);
            let d = des.indexes.get(name);
            // An invalid index is rebuilt even when its definition matches.
            let changed = c.zip(d).is_some_and(|(c, d)| c.definition != d.definition || !c.valid);
            if let Some(c) = c.filter(|_| d.is_none() || changed) {
                self.drop_indexes.push(Change::DropIndex { table: tn.clone(), index: c.clone() });
            }
            if let Some(d) = d.filter(|_| c.is_none() || changed) {
                self.create_indexes.push(Change::CreateIndex { table: tn.clone(), index: d.clone() });
            }
        }

        for dc in &des.columns {
            match cur.column(&dc.name) {
                None => self.columns.push(Change::AddColumn { table: tn.clone(), column: dc.clone() }),
                Some(cc) => self.alter_column(tn, cc, dc),
            }
        }
        for cc in &cur.columns {
            if des.column(&cc.name).is_none() {
                self.columns.push(Change::DropColumn { table: tn.clone(), column: cc.name.clone() });
            }
        }
    }

    fn alter_column(&mut self, tn: &QualifiedName, cur: &Column, des: &Column) {
        let col = || cur.name.clone();
        let t = || tn.clone();
        if cur.serial != des.serial {
            self.unsupported.push(format!(
                "column {tn}.{}: converting between serial and non-serial columns is not supported; use an identity column or migrate manually",
                cur.name
            ));
            return;
        }
        if cur.generated != des.generated {
            self.unsupported.push(format!(
                "column {tn}.{}: changing a generated column expression requires recreating the column",
                cur.name
            ));
            return;
        }
        let type_changed = cur.data_type != des.data_type;
        let default_changed = cur.default != des.default;

        if cur.identity.is_some() && des.identity.is_none() {
            self.columns.push(Change::DropIdentity { table: t(), column: col() });
        }
        // Defaults are dropped before a type change and re-created afterwards, so that an
        // old default never blocks the conversion.
        if cur.default.is_some() && (type_changed || (default_changed && des.default.is_none())) {
            self.columns.push(Change::DropDefault { table: t(), column: col() });
        }
        if type_changed {
            self.columns.push(Change::AlterColumnType {
                table: t(),
                column: col(),
                from: cur.data_type.clone(),
                to: des.data_type.clone(),
            });
        }
        match (cur.nullable, des.nullable) {
            (true, false) => self.columns.push(Change::SetNotNull { table: t(), column: col() }),
            (false, true) => self.columns.push(Change::DropNotNull { table: t(), column: col() }),
            _ => {}
        }
        if let Some(default) = &des.default {
            if default_changed || type_changed {
                self.columns.push(Change::SetDefault { table: t(), column: col(), default: default.clone() });
            }
        }
        match (cur.identity, des.identity) {
            (None, Some(identity)) => {
                self.columns.push(Change::AddIdentity { table: t(), column: col(), identity })
            }
            (Some(a), Some(b)) if a != b => {
                self.columns.push(Change::SetIdentity { table: t(), column: col(), identity: b })
            }
            _ => {}
        }
    }
}

fn union_keys<'a, V>(a: &'a BTreeMap<String, V>, b: &'a BTreeMap<String, V>) -> Vec<&'a String> {
    let mut keys: Vec<&String> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qn(t: &str) -> QualifiedName {
        QualifiedName::new("public", t)
    }

    fn db(tables: Vec<Table>, enums: Vec<EnumType>) -> Database {
        let mut s = Schema::new("public");
        for t in tables {
            s.tables.insert(t.name.name.clone(), t);
        }
        for e in enums {
            s.enums.insert(e.name.name.clone(), e);
        }
        let mut d = Database::default();
        d.schemas.insert("public".into(), s);
        d
    }

    fn users() -> Table {
        let mut t = Table::new(qn("users"));
        let mut id = Column::new("id", "bigint");
        id.nullable = false;
        id.identity = Some(Identity::ByDefault);
        t.columns.push(id);
        t.columns.push(Column::new("email", "text"));
        t.constraints.insert(
            "users_pkey".into(),
            Constraint {
                name: "users_pkey".into(),
                kind: ConstraintKind::PrimaryKey,
                definition: "PRIMARY KEY (id)".into(),
                references: None,
            },
        );
        t
    }

    fn posts() -> Table {
        let mut t = Table::new(qn("posts"));
        t.columns.push(Column::new("id", "bigint"));
        t.columns.push(Column::new("user_id", "bigint"));
        t.constraints.insert(
            "posts_user_id_fkey".into(),
            Constraint {
                name: "posts_user_id_fkey".into(),
                kind: ConstraintKind::ForeignKey,
                definition: "FOREIGN KEY (user_id) REFERENCES public.users(id)".into(),
                references: Some(qn("users")),
            },
        );
        t.indexes.insert(
            "posts_user_id_idx".into(),
            Index::new(
                "posts_user_id_idx",
                "CREATE INDEX posts_user_id_idx ON public.posts USING btree (user_id)",
            ),
        );
        t
    }

    fn kinds(changes: &[Change]) -> Vec<String> {
        changes.iter().map(Change::describe).collect()
    }

    #[test]
    fn invalid_indexes_are_rebuilt_or_dropped() {
        let desired = db(vec![users(), posts()], vec![]);
        let mut current = desired.clone();
        let posts = current.schemas.get_mut("public").unwrap().tables.get_mut("posts").unwrap();
        posts.indexes.get_mut("posts_user_id_idx").unwrap().valid = false;
        assert_eq!(
            kinds(&diff(&current, &desired).unwrap()),
            [
                "drop invalid index posts_user_id_idx on public.posts",
                "create index posts_user_id_idx on public.posts"
            ]
        );

        let mut desired_without = desired.clone();
        desired_without.schemas.get_mut("public").unwrap().tables.get_mut("posts").unwrap().indexes.clear();
        assert_eq!(
            kinds(&diff(&current, &desired_without).unwrap()),
            ["drop invalid index posts_user_id_idx on public.posts"]
        );
    }

    #[test]
    fn identical_databases_produce_no_changes() {
        let a = db(vec![users(), posts()], vec![]);
        assert!(diff(&a, &a.clone()).unwrap().is_empty());
    }

    #[test]
    fn create_from_scratch_orders_fks_after_tables_and_indexes() {
        let changes = diff(&Database::default(), &db(vec![users(), posts()], vec![])).unwrap();
        assert_eq!(
            kinds(&changes),
            vec![
                "create schema public",
                "create table public.posts",
                "create table public.users",
                "create index posts_user_id_idx on public.posts",
                "add constraint posts_user_id_fkey on public.posts",
            ]
        );
        assert!(changes.iter().all(|c| !c.is_destructive()));
    }

    #[test]
    fn dropping_tables_drops_fks_first_and_is_destructive() {
        let changes = diff(&db(vec![users(), posts()], vec![]), &db(vec![], vec![])).unwrap();
        assert_eq!(
            kinds(&changes),
            vec![
                "drop constraint posts_user_id_fkey on public.posts",
                "drop table public.posts",
                "drop table public.users",
            ]
        );
        assert_eq!(changes.iter().filter(|c| c.is_destructive()).count(), 2);
    }

    #[test]
    fn column_changes() {
        let mut desired = users();
        desired.columns[1].data_type = "character varying(320)".into();
        desired.columns[1].nullable = false;
        desired.columns[1].default = Some("''::character varying".into());
        desired.columns.push(Column::new("name", "text"));
        let changes = diff(&db(vec![users()], vec![]), &db(vec![desired], vec![])).unwrap();
        assert_eq!(
            kinds(&changes),
            vec![
                "change type of public.users.email from text to character varying(320)",
                "set public.users.email NOT NULL",
                "set default of public.users.email",
                "add column public.users.name",
            ]
        );
    }

    #[test]
    fn changed_constraint_is_dropped_and_recreated() {
        let mut desired = posts();
        desired.constraints.get_mut("posts_user_id_fkey").unwrap().definition =
            "FOREIGN KEY (user_id) REFERENCES public.users(id) ON DELETE CASCADE".into();
        let changes = diff(&db(vec![users(), posts()], vec![]), &db(vec![users(), desired], vec![])).unwrap();
        assert_eq!(
            kinds(&changes),
            vec![
                "drop constraint posts_user_id_fkey on public.posts",
                "add constraint posts_user_id_fkey on public.posts",
            ]
        );
    }

    #[test]
    fn enum_values_can_be_added_but_not_removed() {
        let e = |vals: &[&str]| EnumType {
            name: qn("status"),
            values: vals.iter().map(|s| s.to_string()).collect(),
        };
        let changes =
            diff(&db(vec![], vec![e(&["b", "d"])]), &db(vec![], vec![e(&["a", "b", "c", "d"])])).unwrap();
        assert_eq!(
            changes,
            vec![
                Change::AddEnumValue {
                    name: qn("status"),
                    value: "a".into(),
                    position: EnumPosition::Before("b".into())
                },
                Change::AddEnumValue {
                    name: qn("status"),
                    value: "c".into(),
                    position: EnumPosition::After("b".into())
                },
            ]
        );
        let err = diff(&db(vec![], vec![e(&["a", "b"])]), &db(vec![], vec![e(&["b", "a"])])).unwrap_err();
        assert!(matches!(err, Error::Unsupported(_)));
    }
}
