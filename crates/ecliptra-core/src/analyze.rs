//! Static analysis of a [`Plan`]: finds destructive, blocking, breaking and unoptimized
//! changes before they run.
//!
//! The analysis works on the engine-agnostic model (the [`Change`]s of a plan plus the
//! current and desired [`Database`]s), never on SQL text. Every rule has a stable ID, a
//! [`Category`] and a default [`Severity`]; both the severity and whether a rule runs at
//! all can be overridden with an [`AnalysisConfig`]. The rules are documented, one section
//! each, in `docs/analysis.md`.

use crate::diff::Change;
use crate::error::{Error, Result};
use crate::model::{ConstraintKind, Database, QualifiedName};
use crate::plan::Plan;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

/// How bad the worst realistic outcome of a finding is. Ordered from least to most severe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    /// Schema-design advice.
    Low,
    /// Can break applications or slow queries down; data and the apply itself are safe.
    Medium,
    /// Production impact while the change runs (long locks, table rewrites), or a
    /// statement that is likely to fail on existing data.
    High,
    /// Data is lost permanently.
    Critical,
}

impl Severity {
    pub const ALL: [Severity; 4] = [Severity::Critical, Severity::High, Severity::Medium, Severity::Low];

    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Low => "low",
            Severity::Medium => "medium",
            Severity::High => "high",
            Severity::Critical => "critical",
        }
    }
}

impl fmt::Display for Severity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Severity {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Ok(Severity::Low),
            "medium" => Ok(Severity::Medium),
            "high" => Ok(Severity::High),
            "critical" => Ok(Severity::Critical),
            _ => Err(format!("unknown severity {s:?} (expected low, medium, high or critical)")),
        }
    }
}

/// What kind of risk a rule is about. Independent of the severity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    /// Data is lost.
    Destructive,
    /// Long locks or table rewrites.
    Locking,
    /// Can fail on existing data or break running applications.
    Compatibility,
    /// The resulting schema performs worse.
    Performance,
}

/// One issue found in a plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    /// Stable rule ID, e.g. `L003`.
    pub rule: &'static str,
    /// Rule name, e.g. `set-not-null-scan`.
    pub name: &'static str,
    /// Effective severity, after configuration overrides.
    pub severity: Severity,
    pub category: Category,
    /// The affected object: `schema`, `schema.table` or `schema.table.member` (column,
    /// constraint or index name).
    pub object: String,
    /// What happens.
    pub message: String,
    /// A safer way to get the same result, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// Index into [`Plan::steps`] of the step that caused the finding.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<usize>,
    /// True when `--allow-destructive` (or `apply.allow_destructive`) covers this finding,
    /// so it never fails the analysis.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub allowed: bool,
}

/// Static description of a rule.
#[derive(Debug)]
pub struct Rule {
    pub id: &'static str,
    pub name: &'static str,
    pub category: Category,
    pub default_severity: Severity,
    /// One-line description.
    pub summary: &'static str,
    /// Findings of this rule are covered by the `allow_destructive` opt-in.
    pub covered_by_allow_destructive: bool,
    check: fn(&AnalysisContext, &mut Vec<Draft>),
}

/// What a rule check reports; the rule's metadata completes it into a [`Finding`].
struct Draft {
    step: Option<usize>,
    object: String,
    message: String,
    hint: Option<String>,
}

/// Everything a rule may look at.
pub struct AnalysisContext<'a> {
    pub current: &'a Database,
    pub desired: &'a Database,
    pub plan: &'a Plan,
}

impl AnalysisContext<'_> {
    /// True when the table exists in the live database, i.e. it may hold rows and be in use.
    /// Tables created by the same plan are empty and unused, so lock and data rules skip them.
    fn existing(&self, table: &QualifiedName) -> bool {
        self.current.table(table).is_some()
    }

    fn changes(&self) -> impl Iterator<Item = (usize, &Change)> {
        self.plan.steps.iter().enumerate().map(|(i, s)| (i, &s.change))
    }

    fn any_change(&self, pred: impl Fn(&Change) -> bool) -> bool {
        self.plan.steps.iter().any(|s| pred(&s.change))
    }

    fn table_dropped(&self, table: &QualifiedName) -> bool {
        self.any_change(|c| matches!(c, Change::DropTable { name } if name == table))
    }
}

/// Per-rule configuration override.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleSetting {
    Off,
    Severity(Severity),
}

impl FromStr for RuleSetting {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("off") {
            Ok(RuleSetting::Off)
        } else {
            s.parse().map(RuleSetting::Severity).map_err(|_| {
                format!("invalid rule setting {s:?} (expected off, low, medium, high or critical)")
            })
        }
    }
}

/// Silences one rule on the objects matching a glob (`*` any run of characters, `?` one).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ignore {
    pub rule: String,
    pub object: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct AnalysisConfig {
    /// Rule ID (case-insensitive) → override.
    pub rules: BTreeMap<String, RuleSetting>,
    pub ignore: Vec<Ignore>,
    /// Findings of rules covered by `allow_destructive` never fail the analysis.
    pub allow_destructive: bool,
}

impl AnalysisConfig {
    /// Fails on unknown rule IDs, so that a typo in the configuration doesn't silently do nothing.
    pub fn validate(&self) -> Result<()> {
        let unknown: Vec<String> = self
            .rules
            .keys()
            .chain(self.ignore.iter().map(|i| &i.rule))
            .filter(|id| rule(id).is_none())
            .map(|id| format!("unknown analysis rule {id:?}"))
            .collect();
        if unknown.is_empty() {
            Ok(())
        } else {
            Err(Error::Analysis(unknown))
        }
    }

    fn ignored(&self, rule: &str, object: &str) -> bool {
        self.ignore.iter().any(|i| i.rule.eq_ignore_ascii_case(rule) && glob_match(&i.object, object))
    }
}

/// The findings of one analysis, most severe first, then in plan order.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Report {
    pub findings: Vec<Finding>,
}

impl Report {
    pub fn is_empty(&self) -> bool {
        self.findings.is_empty()
    }

    pub fn max_severity(&self) -> Option<Severity> {
        self.findings.iter().map(|f| f.severity).max()
    }

    pub fn count(&self, severity: Severity) -> usize {
        self.findings.iter().filter(|f| f.severity == severity).count()
    }

    /// Findings at or above `threshold` that are not covered by an opt-in.
    pub fn blocking(&self, threshold: Severity) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(move |f| f.severity >= threshold && !f.allowed)
    }

    /// Findings caused by plan step `step`.
    pub fn for_step(&self, step: usize) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(move |f| f.step == Some(step))
    }
}

/// Runs every enabled rule against the plan.
pub fn analyze(ctx: &AnalysisContext, cfg: &AnalysisConfig) -> Report {
    let mut findings = Vec::new();
    for rule in RULES {
        let setting = cfg.rules.iter().find(|(id, _)| id.eq_ignore_ascii_case(rule.id)).map(|(_, s)| s);
        let severity = match setting {
            Some(RuleSetting::Off) => continue,
            Some(RuleSetting::Severity(s)) => *s,
            None => rule.default_severity,
        };
        let mut drafts = Vec::new();
        (rule.check)(ctx, &mut drafts);
        for d in drafts {
            if cfg.ignored(rule.id, &d.object) {
                continue;
            }
            findings.push(Finding {
                rule: rule.id,
                name: rule.name,
                severity,
                category: rule.category,
                object: d.object,
                message: d.message,
                hint: d.hint,
                step: d.step,
                allowed: cfg.allow_destructive && rule.covered_by_allow_destructive,
            });
        }
    }
    findings.sort_by(|a, b| {
        b.severity.cmp(&a.severity).then(a.step.unwrap_or(usize::MAX).cmp(&b.step.unwrap_or(usize::MAX)))
    });
    Report { findings }
}

/// Looks a rule up by ID (case-insensitive).
pub fn rule(id: &str) -> Option<&'static Rule> {
    RULES.iter().find(|r| r.id.eq_ignore_ascii_case(id))
}

/// Matches `text` against `pattern`, where `*` matches any run of characters and `?` one.
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|&c| c == '*')
}

fn member(table: &QualifiedName, name: &str) -> String {
    format!("{table}.{name}")
}

fn constraint_kind(kind: ConstraintKind) -> &'static str {
    match kind {
        ConstraintKind::PrimaryKey => "primary key",
        ConstraintKind::Unique => "unique constraint",
        ConstraintKind::Check => "check constraint",
        ConstraintKind::Exclusion => "exclusion constraint",
        ConstraintKind::ForeignKey => "foreign key",
    }
}

// ---------------------------------------------------------------------------------------
// Rules. Keep IDs stable and never reuse one. Every rule needs a section in docs/analysis.md.

pub static RULES: &[Rule] = &[
    Rule {
        id: "D001",
        name: "drop-schema",
        category: Category::Destructive,
        default_severity: Severity::Critical,
        summary: "Drops a schema and every object in it.",
        covered_by_allow_destructive: true,
        check: d001_drop_schema,
    },
    Rule {
        id: "D002",
        name: "drop-table",
        category: Category::Destructive,
        default_severity: Severity::Critical,
        summary: "Drops a table and all its rows.",
        covered_by_allow_destructive: true,
        check: d002_drop_table,
    },
    Rule {
        id: "D003",
        name: "drop-column",
        category: Category::Destructive,
        default_severity: Severity::Critical,
        summary: "Drops a column and its data.",
        covered_by_allow_destructive: true,
        check: d003_drop_column,
    },
    Rule {
        id: "D004",
        name: "drop-enum",
        category: Category::Destructive,
        default_severity: Severity::Critical,
        summary: "Drops an enum type.",
        covered_by_allow_destructive: true,
        check: d004_drop_enum,
    },
    Rule {
        id: "L002",
        name: "non-concurrent-index",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "Builds an index on an existing table without CONCURRENTLY, blocking writes.",
        covered_by_allow_destructive: false,
        check: l002_non_concurrent_index,
    },
    Rule {
        id: "L003",
        name: "set-not-null-scan",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "SET NOT NULL scans the whole table under an ACCESS EXCLUSIVE lock and fails on NULLs.",
        covered_by_allow_destructive: false,
        check: l003_set_not_null,
    },
    Rule {
        id: "L004",
        name: "validating-constraint",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "Adds a foreign key or check constraint that validates every existing row under lock.",
        covered_by_allow_destructive: false,
        check: l004_validating_constraint,
    },
    Rule {
        id: "L005",
        name: "index-backed-constraint",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "Adds a primary key, unique or exclusion constraint whose index is built under lock.",
        covered_by_allow_destructive: false,
        check: l005_index_backed_constraint,
    },
    Rule {
        id: "C001",
        name: "not-null-without-default",
        category: Category::Compatibility,
        default_severity: Severity::High,
        summary: "Adds a NOT NULL column without a default to an existing table; fails if it has rows.",
        covered_by_allow_destructive: false,
        check: c001_not_null_without_default,
    },
    Rule {
        id: "C002",
        name: "drop-default",
        category: Category::Compatibility,
        default_severity: Severity::Medium,
        summary: "Removes a column default that inserts may rely on.",
        covered_by_allow_destructive: false,
        check: c002_drop_default,
    },
    Rule {
        id: "C003",
        name: "drop-constraint",
        category: Category::Compatibility,
        default_severity: Severity::Medium,
        summary: "Drops a constraint without re-creating it; the database stops enforcing it.",
        covered_by_allow_destructive: false,
        check: c003_drop_constraint,
    },
    Rule {
        id: "C006",
        name: "drop-identity",
        category: Category::Compatibility,
        default_severity: Severity::Medium,
        summary: "A column stops generating values; inserts that omit it may fail.",
        covered_by_allow_destructive: false,
        check: c006_drop_identity,
    },
    Rule {
        id: "P005",
        name: "drop-index",
        category: Category::Performance,
        default_severity: Severity::Medium,
        summary: "Drops an index without re-creating it; queries that used it get slower.",
        covered_by_allow_destructive: false,
        check: p005_drop_index,
    },
];

fn d001_drop_schema(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::DropSchema { name } = c {
            out.push(Draft {
                step: Some(i),
                object: name.clone(),
                message: format!("drops schema {name} and every object in it"),
                hint: Some("back up anything that is still needed before applying".into()),
            });
        }
    }
}

fn d002_drop_table(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::DropTable { name } = c {
            out.push(Draft {
                step: Some(i),
                object: name.to_string(),
                message: format!("drops table {name} and all its rows"),
                hint: Some(
                    "if this is a rename, run ALTER TABLE ... RENAME TO ... by hand first; ecliptra sees renames as drop + create".into(),
                ),
            });
        }
    }
}

fn d003_drop_column(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::DropColumn { table, column } = c {
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!("drops column {table}.{column} and its data"),
                hint: Some(
                    "deploy application code that no longer reads or writes the column first; for a rename, run ALTER TABLE ... RENAME COLUMN by hand".into(),
                ),
            });
        }
    }
}

fn d004_drop_enum(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::DropEnum { name } = c {
            out.push(Draft {
                step: Some(i),
                object: name.to_string(),
                message: format!("drops enum type {name}"),
                hint: None,
            });
        }
    }
}

fn l002_non_concurrent_index(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::CreateIndex { table, index } = c {
            if ctx.existing(table) {
                out.push(Draft {
                    step: Some(i),
                    object: member(table, &index.name),
                    message: format!(
                        "CREATE INDEX {} blocks writes to {table} until the index is built",
                        index.name
                    ),
                    hint: Some(
                        "create it beforehand with CREATE INDEX CONCURRENTLY (same name and definition, outside a transaction); ecliptra then sees it as in sync".into(),
                    ),
                });
            }
        }
    }
}

fn l003_set_not_null(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::SetNotNull { table, column } = c {
            if ctx.existing(table) {
                out.push(Draft {
                    step: Some(i),
                    object: member(table, column),
                    message: format!(
                        "SET NOT NULL scans all of {table} under an ACCESS EXCLUSIVE lock, and fails if any {column} is NULL"
                    ),
                    hint: Some(format!(
                        "ADD CONSTRAINT ... CHECK ({column} IS NOT NULL) NOT VALID, then VALIDATE CONSTRAINT; SET NOT NULL then skips the scan"
                    )),
                });
            }
        }
    }
}

fn l004_validating_constraint(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AddConstraint { table, constraint } = c else { continue };
        if !ctx.existing(table) || constraint.definition.contains("NOT VALID") {
            continue;
        }
        let message = match constraint.kind {
            ConstraintKind::ForeignKey => format!(
                "adding foreign key {} checks every row of {table} while holding SHARE ROW EXCLUSIVE locks on it and the referenced table",
                constraint.name
            ),
            ConstraintKind::Check => format!(
                "adding check constraint {} scans all of {table} under an ACCESS EXCLUSIVE lock",
                constraint.name
            ),
            _ => continue,
        };
        out.push(Draft {
            step: Some(i),
            object: member(table, &constraint.name),
            message,
            hint: Some(
                "add it by hand with NOT VALID, then run ALTER TABLE ... VALIDATE CONSTRAINT, which takes a weaker lock".into(),
            ),
        });
    }
}

fn l005_index_backed_constraint(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AddConstraint { table, constraint } = c else { continue };
        if !ctx.existing(table) {
            continue;
        }
        let hint = match constraint.kind {
            ConstraintKind::PrimaryKey | ConstraintKind::Unique => {
                "CREATE UNIQUE INDEX CONCURRENTLY first, then ALTER TABLE ... ADD CONSTRAINT ... USING INDEX"
            }
            ConstraintKind::Exclusion => "there is no online alternative; apply it in a maintenance window",
            _ => continue,
        };
        out.push(Draft {
            step: Some(i),
            object: member(table, &constraint.name),
            message: format!(
                "adding {} {} builds its index on {table} under an ACCESS EXCLUSIVE lock",
                constraint_kind(constraint.kind),
                constraint.name
            ),
            hint: Some(hint.into()),
        });
    }
}

fn c001_not_null_without_default(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AddColumn { table, column } = c else { continue };
        let fills_itself = column.default.is_some()
            || column.identity.is_some()
            || column.serial
            || column.generated.is_some();
        if ctx.existing(table) && !column.nullable && !fills_itself {
            out.push(Draft {
                step: Some(i),
                object: member(table, &column.name),
                message: format!(
                    "adding NOT NULL column {table}.{} without a default fails if {table} has any rows",
                    column.name
                ),
                hint: Some("give it a default, or add it nullable, backfill it, then set NOT NULL".into()),
            });
        }
    }
}

fn c002_drop_default(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::DropDefault { table, column } = c else { continue };
        // A type change drops the default and sets it again afterwards: not a removal.
        let restored = ctx.any_change(
            |c| matches!(c, Change::SetDefault { table: t, column: col, .. } if t == table && col == column),
        );
        if !restored {
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!(
                    "removes the default of {table}.{column}; inserts that omit the column now store NULL or fail"
                ),
                hint: Some("deploy application code that always sets the column first".into()),
            });
        }
    }
}

fn c003_drop_constraint(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::DropConstraint { table, constraint } = c else { continue };
        let re_added = ctx.any_change(
            |c| matches!(c, Change::AddConstraint { table: t, constraint: k } if t == table && k.name == constraint.name),
        );
        if re_added || ctx.table_dropped(table) {
            continue;
        }
        out.push(Draft {
            step: Some(i),
            object: member(table, &constraint.name),
            message: format!(
                "drops {} {} on {table}; the database stops enforcing it",
                constraint_kind(constraint.kind),
                constraint.name
            ),
            hint: Some("make sure no application relies on it".into()),
        });
    }
}

fn c006_drop_identity(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        if let Change::DropIdentity { table, column } = c {
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!(
                    "{table}.{column} stops generating values; inserts that omit it now store NULL or fail"
                ),
                hint: Some("deploy application code that supplies the value first".into()),
            });
        }
    }
}

fn p005_drop_index(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::DropIndex { table, index } = c else { continue };
        let recreated = ctx.any_change(
            |c| matches!(c, Change::CreateIndex { table: t, index: x } if t == table && x.name == index.name),
        );
        if recreated || ctx.table_dropped(table) {
            continue;
        }
        out.push(Draft {
            step: Some(i),
            object: member(table, &index.name),
            message: format!("drops index {} on {table}; queries that used it may get slower", index.name),
            hint: Some(
                "check pg_stat_user_indexes.idx_scan (or your engine's equivalent) before dropping".into(),
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use crate::plan::Step;

    fn qn(t: &str) -> QualifiedName {
        QualifiedName::new("public", t)
    }

    fn table(name: &str) -> Table {
        let mut t = Table::new(qn(name));
        t.columns.push(Column::new("id", "bigint"));
        t
    }

    fn db(tables: Vec<Table>) -> Database {
        let mut s = Schema::new("public");
        for t in tables {
            s.tables.insert(t.name.name.clone(), t);
        }
        let mut d = Database::default();
        d.schemas.insert("public".into(), s);
        d
    }

    fn plan(changes: Vec<Change>) -> Plan {
        Plan {
            steps: changes
                .into_iter()
                .map(|change| Step {
                    description: change.describe(),
                    destructive: change.is_destructive(),
                    statements: vec![],
                    change,
                })
                .collect(),
        }
    }

    fn run(current: &Database, changes: Vec<Change>, cfg: &AnalysisConfig) -> Report {
        let plan = plan(changes);
        analyze(&AnalysisContext { current, desired: &Database::default(), plan: &plan }, cfg)
    }

    fn ids(r: &Report) -> Vec<&'static str> {
        r.findings.iter().map(|f| f.rule).collect()
    }

    fn index(name: &str) -> Index {
        Index { name: name.into(), definition: format!("CREATE INDEX {name} ON public.t USING btree (id)") }
    }

    fn constraint(name: &str, kind: ConstraintKind, definition: &str) -> Constraint {
        Constraint { name: name.into(), kind, definition: definition.into(), references: None }
    }

    fn existing() -> Database {
        db(vec![table("t")])
    }

    #[test]
    fn destructive_rules_match_is_destructive() {
        let changes = vec![
            Change::DropSchema { name: "old".into() },
            Change::DropTable { name: qn("t") },
            Change::DropColumn { table: qn("t"), column: "c".into() },
            Change::DropEnum { name: qn("e") },
        ];
        assert!(changes.iter().all(Change::is_destructive));
        let r = run(&existing(), changes, &AnalysisConfig::default());
        assert_eq!(ids(&r), ["D001", "D002", "D003", "D004"]);
        assert!(r.findings.iter().all(|f| f.severity == Severity::Critical && !f.allowed));
        for rule in RULES {
            assert_eq!(rule.covered_by_allow_destructive, rule.id.starts_with('D'), "{}", rule.id);
        }
    }

    #[test]
    fn allow_destructive_covers_only_destructive_rules() {
        let cfg = AnalysisConfig { allow_destructive: true, ..Default::default() };
        let r = run(
            &existing(),
            vec![
                Change::DropTable { name: qn("t") },
                Change::CreateIndex { table: qn("t"), index: index("t_idx") },
            ],
            &cfg,
        );
        assert_eq!(ids(&r), ["D002", "L002"]);
        assert_eq!(r.blocking(Severity::High).map(|f| f.rule).collect::<Vec<_>>(), ["L002"]);
    }

    #[test]
    fn lock_and_data_rules_skip_new_tables() {
        let changes = |name: &str| {
            let mut col = Column::new("c", "text");
            col.nullable = false;
            vec![
                Change::AddColumn { table: qn(name), column: col },
                Change::SetNotNull { table: qn(name), column: "id".into() },
                Change::CreateIndex { table: qn(name), index: index("i") },
                Change::AddConstraint {
                    table: qn(name),
                    constraint: constraint(
                        "fk",
                        ConstraintKind::ForeignKey,
                        "FOREIGN KEY (id) REFERENCES public.x(id)",
                    ),
                },
                Change::AddConstraint {
                    table: qn(name),
                    constraint: constraint("pk", ConstraintKind::PrimaryKey, "PRIMARY KEY (id)"),
                },
            ]
        };
        let r = run(&existing(), changes("t"), &AnalysisConfig::default());
        assert_eq!(ids(&r), ["C001", "L003", "L002", "L004", "L005"]);
        let r = run(&existing(), changes("brand_new"), &AnalysisConfig::default());
        assert!(r.is_empty(), "{:?}", r.findings);
    }

    #[test]
    fn validating_constraint_rules() {
        let add = |kind, def: &str| Change::AddConstraint {
            table: qn("t"),
            constraint: constraint("k", kind, def),
        };
        let r = run(
            &existing(),
            vec![
                add(ConstraintKind::Check, "CHECK ((id > 0))"),
                add(ConstraintKind::Check, "CHECK ((id > 0)) NOT VALID"),
                add(ConstraintKind::Unique, "UNIQUE (id)"),
                add(ConstraintKind::Exclusion, "EXCLUDE USING gist (id WITH =)"),
            ],
            &AnalysisConfig::default(),
        );
        assert_eq!(ids(&r), ["L004", "L005", "L005"]);
        assert!(r.findings[2].hint.as_deref().unwrap().contains("maintenance window"));
    }

    #[test]
    fn not_null_column_with_values_is_fine() {
        let mut with_default = Column::new("a", "boolean");
        with_default.nullable = false;
        with_default.default = Some("true".into());
        let mut identity = Column::new("b", "bigint");
        identity.nullable = false;
        identity.identity = Some(Identity::Always);
        let nullable = Column::new("c", "text");
        let r = run(
            &existing(),
            [with_default, identity, nullable]
                .into_iter()
                .map(|column| Change::AddColumn { table: qn("t"), column })
                .collect(),
            &AnalysisConfig::default(),
        );
        assert!(r.is_empty(), "{:?}", r.findings);
    }

    #[test]
    fn replaced_objects_are_not_reported_as_removed() {
        let fk = constraint("fk", ConstraintKind::ForeignKey, "FOREIGN KEY (id) REFERENCES public.x(id)");
        let r = run(
            &existing(),
            vec![
                Change::DropConstraint { table: qn("t"), constraint: fk.clone() },
                Change::DropIndex { table: qn("t"), index: index("i") },
                Change::DropDefault { table: qn("t"), column: "id".into() },
                Change::AlterColumnType {
                    table: qn("t"),
                    column: "id".into(),
                    from: "int".into(),
                    to: "bigint".into(),
                },
                Change::SetDefault { table: qn("t"), column: "id".into(), default: "0".into() },
                Change::CreateIndex { table: qn("t"), index: index("i") },
                Change::AddConstraint { table: qn("t"), constraint: fk },
            ],
            &AnalysisConfig::default(),
        );
        // Only the lock rules for re-creating the index and FK remain.
        assert_eq!(ids(&r), ["L002", "L004"]);
    }

    #[test]
    fn removed_objects_are_reported() {
        let fk = constraint("fk", ConstraintKind::ForeignKey, "FOREIGN KEY (id) REFERENCES public.x(id)");
        let r = run(
            &existing(),
            vec![
                Change::DropConstraint { table: qn("t"), constraint: fk },
                Change::DropIndex { table: qn("t"), index: index("i") },
                Change::DropIdentity { table: qn("t"), column: "id".into() },
                Change::DropDefault { table: qn("t"), column: "id".into() },
            ],
            &AnalysisConfig::default(),
        );
        assert_eq!(ids(&r), ["C003", "P005", "C006", "C002"]);
        assert!(r.findings.iter().all(|f| f.severity == Severity::Medium));
    }

    #[test]
    fn constraints_of_dropped_tables_are_not_reported_twice() {
        let fk = constraint("fk", ConstraintKind::ForeignKey, "FOREIGN KEY (id) REFERENCES public.x(id)");
        let r = run(
            &existing(),
            vec![
                Change::DropConstraint { table: qn("t"), constraint: fk },
                Change::DropTable { name: qn("t") },
            ],
            &AnalysisConfig::default(),
        );
        assert_eq!(ids(&r), ["D002"]);
    }

    #[test]
    fn overrides_and_ignores() {
        let changes = || {
            vec![
                Change::DropColumn { table: qn("t"), column: "legacy_name".into() },
                Change::DropColumn { table: qn("t"), column: "email".into() },
                Change::CreateIndex { table: qn("t"), index: index("i") },
                Change::DropIndex { table: qn("t"), index: index("j") },
            ]
        };
        let cfg = AnalysisConfig {
            rules: [
                ("L002".to_string(), RuleSetting::Severity(Severity::Low)),
                ("p005".into(), RuleSetting::Off),
            ]
            .into_iter()
            .collect(),
            ignore: vec![Ignore {
                rule: "d003".into(),
                object: "public.t.legacy_*".into(),
                reason: "retired".into(),
            }],
            allow_destructive: false,
        };
        cfg.validate().unwrap();
        let r = run(&existing(), changes(), &cfg);
        assert_eq!(ids(&r), ["D003", "L002"]);
        assert_eq!(r.findings[0].object, "public.t.email");
        assert_eq!(r.findings[1].severity, Severity::Low);
        assert_eq!(r.max_severity(), Some(Severity::Critical));
        assert_eq!(r.count(Severity::Low), 1);
    }

    #[test]
    fn unknown_rules_are_rejected() {
        let cfg =
            AnalysisConfig { rules: [("X999".to_string(), RuleSetting::Off)].into(), ..Default::default() };
        assert!(matches!(cfg.validate(), Err(Error::Analysis(_))));
        let cfg = AnalysisConfig {
            ignore: vec![Ignore { rule: "Z1".into(), object: "*".into(), reason: "x".into() }],
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn findings_are_sorted_by_severity_then_step() {
        let r = run(
            &existing(),
            vec![
                Change::DropIndex { table: qn("t"), index: index("j") },
                Change::CreateIndex { table: qn("t"), index: index("i") },
                Change::DropColumn { table: qn("t"), column: "c".into() },
            ],
            &AnalysisConfig::default(),
        );
        assert_eq!(ids(&r), ["D003", "L002", "P005"]);
        assert_eq!(r.for_step(1).map(|f| f.rule).collect::<Vec<_>>(), ["L002"]);
    }

    #[test]
    fn severity_parsing_and_order() {
        assert_eq!("HIGH".parse::<Severity>(), Ok(Severity::High));
        assert!("urgent".parse::<Severity>().is_err());
        assert!(Severity::Critical > Severity::High && Severity::Medium > Severity::Low);
        assert_eq!("off".parse::<RuleSetting>(), Ok(RuleSetting::Off));
        assert_eq!("low".parse::<RuleSetting>(), Ok(RuleSetting::Severity(Severity::Low)));
    }

    #[test]
    fn globs() {
        assert!(glob_match("public.users.*", "public.users.legacy"));
        assert!(glob_match("*.legacy_?", "public.t.legacy_a"));
        assert!(glob_match("*", ""));
        assert!(!glob_match("public.users", "public.users.x"));
        assert!(!glob_match("a?c", "ac"));
        assert!(glob_match("a*b*c", "axxbyyc"));
    }

    #[test]
    fn rule_table_is_consistent() {
        let mut seen = std::collections::HashSet::new();
        for r in RULES {
            assert!(seen.insert(r.id), "duplicate rule ID {}", r.id);
            let prefix = match r.category {
                Category::Destructive => 'D',
                Category::Locking => 'L',
                Category::Compatibility => 'C',
                Category::Performance => 'P',
            };
            assert!(r.id.starts_with(prefix), "{} has the wrong prefix", r.id);
        }
    }

    #[test]
    fn every_rule_is_documented() {
        let docs = include_str!("../../../docs/analysis.md");
        for r in RULES {
            let heading = format!("### {} {}", r.id, r.name);
            assert!(docs.contains(&heading), "docs/analysis.md has no section {heading:?}");
        }
    }
}
