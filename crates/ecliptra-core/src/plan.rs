//! A [`Plan`] is an ordered list of rendered [`Step`]s, ready for review or execution.

use crate::diff::{diff, Change};
use crate::driver::Dialect;
use crate::error::{Error, Result};
use crate::model::ConstraintKind;
use crate::model::Database;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Serialize)]
pub struct Step {
    pub description: String,
    pub destructive: bool,
    pub statements: Vec<String>,
    pub change: Change,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Plan {
    pub steps: Vec<Step>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn destructive_steps(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| s.destructive)
    }

    pub fn statements(&self) -> impl Iterator<Item = &str> {
        self.steps.iter().flat_map(|s| s.statements.iter().map(String::as_str))
    }

    /// The plan as a single SQL script.
    pub fn to_sql(&self) -> String {
        self.statements().map(|s| format!("{s};\n")).collect()
    }

    /// Stable hash of the SQL statements. Used to make sure the plan that was reviewed
    /// is exactly the plan that gets applied.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        for s in self.statements() {
            h.update(s.as_bytes());
            h.update([0u8]);
        }
        hex::encode(h.finalize())[..16].to_string()
    }

    /// Fails if the plan has destructive steps and they were not allowed.
    pub fn ensure_allowed(&self, allow_destructive: bool) -> Result<()> {
        let destructive: Vec<String> = self.destructive_steps().map(|s| s.description.clone()).collect();
        if destructive.is_empty() || allow_destructive {
            Ok(())
        } else {
            Err(Error::DestructiveNotAllowed(destructive))
        }
    }
}

/// Diffs `current` against `desired` and renders every change with `dialect`.
pub fn build_plan(dialect: &dyn Dialect, current: &Database, desired: &Database) -> Result<Plan> {
    let steps = diff(current, desired)?
        .into_iter()
        .map(|change| Step {
            description: change.describe(),
            destructive: change.is_destructive(),
            statements: dialect.render(&change),
            change,
        })
        .collect();
    Ok(Plan { steps })
}

/// Steps of `plan` that `migrate new --concurrent-indexes` moves into a separate
/// `txmode none` migration, to be built without blocking writes: index builds on tables that
/// exist in `current`, which the dialect can render concurrently. Kept in the regular
/// migration, because moving them would break it or gain nothing:
///
/// * indexes on tables the plan creates (they are empty, a plain build is fast);
/// * an index dropped and re-created under the same name (a concurrent build can't reuse a
///   name that still exists);
/// * a unique index on a table that a foreign key added by the plan references, since the key
///   may need it (an index whose definition the dialect can't read counts as unique).
pub fn concurrent_index_steps(plan: &Plan, current: &Database, dialect: &dyn Dialect) -> BTreeSet<usize> {
    let changes = || plan.steps.iter().map(|s| &s.change);
    plan.steps
        .iter()
        .enumerate()
        .filter(|(_, step)| {
            let Change::CreateIndex { table, index } = &step.change else { return false };
            let replaced = changes().any(
                |c| matches!(c, Change::DropIndex { table: t, index: i } if t == table && i.name == index.name),
            );
            let unique = dialect.index_shape(index).is_none_or(|s| s.unique);
            let referenced = changes().any(|c| {
                matches!(c, Change::AddConstraint { constraint, .. }
                    if constraint.kind == ConstraintKind::ForeignKey && constraint.references.as_ref() == Some(table))
            });
            current.table(table).is_some()
                && !replaced
                && !(unique && referenced)
                && dialect.render_concurrent(&step.change).is_some()
        })
        .map(|(i, _)| i)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analyze::IndexShape;
    use crate::model::{Constraint, Index, QualifiedName, Schema, Table};

    struct D;

    impl Dialect for D {
        fn render(&self, _: &Change) -> Vec<String> {
            vec!["x".into()]
        }
        fn render_database(&self, _: &Database) -> String {
            String::new()
        }
        fn render_concurrent(&self, c: &Change) -> Option<Vec<String>> {
            matches!(c, Change::CreateIndex { .. }).then(|| vec!["y".into()])
        }
        fn index_shape(&self, i: &Index) -> Option<IndexShape> {
            (!i.name.starts_with("opaque")).then(|| IndexShape {
                method: "btree".into(),
                unique: i.name.starts_with("uniq"),
                keys: vec![],
                include: vec![],
                predicate: None,
            })
        }
    }

    fn qn(n: &str) -> QualifiedName {
        QualifiedName::new("public", n)
    }

    fn step(change: Change) -> Step {
        Step { description: change.describe(), destructive: false, statements: vec![], change }
    }

    fn create(table: &str, index: &str) -> Step {
        step(Change::CreateIndex { table: qn(table), index: Index::new(index, "") })
    }

    #[test]
    fn only_safe_index_builds_move() {
        let mut current = Database::default();
        let mut schema = Schema::new("public");
        for t in ["users", "orders"] {
            schema.tables.insert(t.into(), Table::new(qn(t)));
        }
        current.schemas.insert("public".into(), schema);
        let fk = Constraint {
            name: "orders_user_fkey".into(),
            kind: ConstraintKind::ForeignKey,
            definition: String::new(),
            references: Some(qn("users")),
        };
        let plan = Plan {
            steps: vec![
                create("users", "plain_idx"),   // 0: moves
                create("new_table", "new_idx"), // 1: new table
                step(Change::DropIndex { table: qn("orders"), index: Index::new("re_idx", "") }),
                create("orders", "re_idx"),    // 3: replaced
                create("users", "uniq_email"), // 4: FK may need it
                create("users", "opaque_idx"), // 5: unknown shape
                create("orders", "uniq_ref"),  // 6: moves
                step(Change::AddConstraint { table: qn("orders"), constraint: fk }),
            ],
        };
        assert_eq!(concurrent_index_steps(&plan, &current, &D), BTreeSet::from([0, 6]));
    }
}
