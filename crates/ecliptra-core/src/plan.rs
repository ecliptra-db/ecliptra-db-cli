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
    /// Runs after the transaction has committed, outside of it, without blocking writes
    /// (`CREATE INDEX CONCURRENTLY`). Concurrent steps come last. See
    /// [`use_concurrent_indexes`].
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub concurrent: bool,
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

    /// Steps that run in the transaction.
    pub fn transactional_steps(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| !s.concurrent)
    }

    /// Steps that run after the transaction has committed, one statement at a time.
    pub fn concurrent_steps(&self) -> impl Iterator<Item = &Step> {
        self.steps.iter().filter(|s| s.concurrent)
    }

    /// The plan as a single SQL script.
    pub fn to_sql(&self) -> String {
        let mut out = String::new();
        let mut marked = false;
        for step in &self.steps {
            if step.concurrent && !marked {
                out.push_str("-- after the transaction has committed, outside a transaction:\n");
                marked = true;
            }
            for s in &step.statements {
                out.push_str(&format!("{s};\n"));
            }
        }
        out
    }

    /// Stable hash of the SQL statements. Used to make sure the plan that was reviewed
    /// is exactly the plan that gets applied.
    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        let mut marked = false;
        for step in &self.steps {
            // Only plans with concurrent steps hash the boundary, so other fingerprints stay
            // the same as before concurrent steps existed.
            if step.concurrent && !marked {
                h.update(b"\0concurrent\0");
                marked = true;
            }
            for s in &step.statements {
                h.update(s.as_bytes());
                h.update([0u8]);
            }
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
            concurrent: false,
        })
        .collect();
    Ok(Plan { steps })
}

/// Turns the index builds of `plan` that [`concurrent_index_steps`] selects into concurrent
/// steps: rendered with [`Dialect::render_concurrent`], marked [`Step::concurrent`] and moved
/// after every transactional step, in their original order.
pub fn use_concurrent_indexes(mut plan: Plan, current: &Database, dialect: &dyn Dialect) -> Plan {
    let selected = concurrent_index_steps(&plan, current, dialect);
    for &i in &selected {
        let step = &mut plan.steps[i];
        step.statements =
            dialect.render_concurrent(&step.change).expect("selected steps render concurrently");
        step.concurrent = true;
    }
    // Stable: transactional steps keep their order, and so do concurrent ones.
    plan.steps.sort_by_key(|s| s.concurrent);
    plan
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
///
/// An **invalid** index (left by a failed concurrent build) that the plan drops is dropped
/// concurrently too, together with its rebuild, unless the rebuild has to stay in the
/// transaction.
pub fn concurrent_index_steps(plan: &Plan, current: &Database, dialect: &dyn Dialect) -> BTreeSet<usize> {
    let changes = || plan.steps.iter().map(|s| &s.change);
    let creates: BTreeSet<usize> = plan
        .steps
        .iter()
        .enumerate()
        .filter(|(_, step)| {
            let Change::CreateIndex { table, index } = &step.change else { return false };
            let replaced = changes().any(|c| {
                matches!(c, Change::DropIndex { table: t, index: i }
                    if t == table && i.name == index.name && i.valid)
            });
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
        .collect();
    let drops = plan.steps.iter().enumerate().filter(|(_, step)| {
        let Change::DropIndex { table, index } = &step.change else { return false };
        let rebuild = plan.steps.iter().position(
            |s| matches!(&s.change, Change::CreateIndex { table: t, index: i } if t == table && i.name == index.name),
        );
        !index.valid
            && current.table(table).is_some()
            && rebuild.is_none_or(|r| creates.contains(&r))
            && dialect.render_concurrent(&step.change).is_some()
    });
    let drops: Vec<usize> = drops.map(|(i, _)| i).collect();
    let mut selected = creates;
    selected.extend(drops);
    // A rebuild whose invalid predecessor can't be dropped concurrently stays in the
    // transaction with it (it would otherwise run before the drop).
    let stuck: Vec<usize> = selected
        .iter()
        .copied()
        .filter(|&i| {
            let Change::CreateIndex { table, index } = &plan.steps[i].change else { return false };
            plan.steps.iter().enumerate().any(|(j, s)| {
                matches!(&s.change, Change::DropIndex { table: t, index: x } if t == table && x.name == index.name)
                    && !selected.contains(&j)
            })
        })
        .collect();
    for i in stuck {
        selected.remove(&i);
    }
    selected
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
            match c {
                Change::CreateIndex { index, .. } => Some(vec![format!("concurrent create {}", index.name)]),
                Change::DropIndex { index, .. } => Some(vec![format!("concurrent drop {}", index.name)]),
                _ => None,
            }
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
        Step {
            description: change.describe(),
            destructive: false,
            statements: vec![],
            change,
            concurrent: false,
        }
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

    fn current() -> Database {
        let mut current = Database::default();
        let mut schema = Schema::new("public");
        for t in ["users", "orders"] {
            schema.tables.insert(t.into(), Table::new(qn(t)));
        }
        current.schemas.insert("public".into(), schema);
        current
    }

    fn drop_invalid(table: &str, index: &str) -> Step {
        let mut i = Index::new(index, "");
        i.valid = false;
        step(Change::DropIndex { table: qn(table), index: i })
    }

    #[test]
    fn invalid_indexes_are_dropped_and_rebuilt_concurrently() {
        let fk = Constraint {
            name: "fk".into(),
            kind: ConstraintKind::ForeignKey,
            definition: String::new(),
            references: Some(qn("orders")),
        };
        let plan = Plan {
            steps: vec![
                drop_invalid("users", "plain_idx"), // 0: moves with its rebuild
                drop_invalid("users", "gone_idx"),  // 1: moves, no rebuild
                drop_invalid("orders", "uniq_ref"), // 2: rebuild must stay (FK), so it stays too
                create("users", "plain_idx"),       // 3
                create("orders", "uniq_ref"),       // 4
                step(Change::AddConstraint { table: qn("users"), constraint: fk }),
            ],
        };
        assert_eq!(concurrent_index_steps(&plan, &current(), &D), BTreeSet::from([0, 1, 3]));
    }

    #[test]
    fn concurrent_steps_run_last_and_change_the_fingerprint() {
        let add =
            step(Change::AddColumn { table: qn("users"), column: crate::model::Column::new("age", "int") });
        let plan =
            Plan { steps: vec![create("users", "plain_idx"), add.clone(), create("new_table", "n_idx")] };
        let before = plan.fingerprint();
        let plan = use_concurrent_indexes(plan, &current(), &D);
        let order: Vec<(&str, bool)> =
            plan.steps.iter().map(|s| (s.description.as_str(), s.concurrent)).collect();
        assert_eq!(
            order,
            [
                ("add column public.users.age", false),
                ("create index n_idx on public.new_table", false),
                ("create index plain_idx on public.users", true),
            ]
        );
        assert_eq!(plan.steps[2].statements, ["concurrent create plain_idx"]);
        assert_ne!(plan.fingerprint(), before);
        assert!(plan.to_sql().contains("-- after the transaction has committed"));
        // Without concurrent steps nothing changes.
        let plain = Plan { steps: vec![add] };
        let fp = plain.fingerprint();
        assert_eq!(use_concurrent_indexes(plain, &current(), &D).fingerprint(), fp);
    }
}
