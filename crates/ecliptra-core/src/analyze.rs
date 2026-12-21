//! Static analysis of a [`Plan`]: finds destructive, blocking, breaking and unoptimized
//! changes before they run.
//!
//! The analysis works on the engine-agnostic model (the [`Change`]s of a plan plus the
//! current and desired [`Database`]s), never on SQL text. Every rule has a stable ID, a
//! [`Category`] and a default [`Severity`]; both the severity and whether a rule runs at
//! all can be overridden with an [`AnalysisConfig`]. The rules are documented, one section
//! each, in `docs/analysis.md`.

use crate::diff::Change;
use crate::driver::Dialect;
use crate::error::{Error, Result};
use crate::model::{Column, ConstraintKind, Database, QualifiedName, Table};
use crate::plan::Plan;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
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

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Category::Destructive => "destructive",
            Category::Locking => "locking",
            Category::Compatibility => "compatibility",
            Category::Performance => "performance",
        }
    }
}

/// Engine-specific facts about one change, from [`Dialect::assess`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChangeTraits {
    /// The engine rewrites the whole table (type change, column filled by a volatile default).
    pub rewrites_table: bool,
    /// Existing values may be changed silently (truncation, rounding, lost precision).
    pub lossy: bool,
    /// The conversion may reject existing values, so the statement can fail.
    pub may_fail: bool,
    /// The column default is evaluated per row (volatile).
    pub volatile_default: bool,
}

impl ChangeTraits {
    /// What a dialect that knows nothing about its engine assumes: report rather than miss.
    pub fn conservative(change: &Change) -> Self {
        match change {
            Change::AlterColumnType { .. } => {
                Self { rewrites_table: true, may_fail: true, ..Self::default() }
            }
            Change::AddColumn { column, .. } if column.default.is_some() => {
                Self { rewrites_table: true, volatile_default: true, ..Self::default() }
            }
            _ => Self::default(),
        }
    }
}

/// The parts of an index (or of a constraint's index) that the analysis compares, from
/// [`Dialect::index_shape`] and [`Dialect::constraint_columns`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexShape {
    /// Access method, e.g. `btree`.
    pub method: String,
    pub unique: bool,
    /// Key columns or expressions in order, engine-normalized, without sort order.
    pub keys: Vec<String>,
    /// Non-key (covering) columns.
    pub include: Vec<String>,
    /// Predicate of a partial index.
    pub predicate: Option<String>,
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
    /// Answers engine-specific questions (casts, volatility, index definitions).
    pub dialect: &'a dyn Dialect,
    /// Indexes (`schema.index`) that a `txmode none` migration builds or drops with
    /// `CONCURRENTLY`: they don't lock the table, so L002 and L008 skip them.
    pub concurrent_indexes: BTreeSet<QualifiedName>,
}

/// An index or index-backed constraint of a desired table, as the P rules compare them.
struct ShapedIndex {
    name: String,
    shape: IndexShape,
    /// A primary key or unique constraint rather than a plain index.
    constraint: bool,
    /// Plan step creating it, if the plan does.
    created_at: Option<usize>,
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

    fn concurrent(&self, table: &QualifiedName, index: &str) -> bool {
        self.concurrent_indexes.contains(&QualifiedName::new(table.schema.clone(), index.to_string()))
    }

    fn table_dropped(&self, table: &QualifiedName) -> bool {
        self.any_change(|c| matches!(c, Change::DropTable { name } if name == table))
    }

    /// Indexes and primary key / unique constraints of a desired table, with the plan step
    /// that creates each one. Definitions the dialect can't read are skipped.
    fn shaped_indexes(&self, table: &Table) -> Vec<ShapedIndex> {
        let created_index = |name: &str| {
            self.changes().find_map(|(i, c)| match c {
                Change::CreateIndex { table: t, index } if *t == table.name && index.name == name => Some(i),
                _ => None,
            })
        };
        let created_constraint = |name: &str| {
            self.changes().find_map(|(i, c)| match c {
                Change::AddConstraint { table: t, constraint }
                    if *t == table.name && constraint.name == name =>
                {
                    Some(i)
                }
                Change::CreateTable { table: t } if t.name == table.name => Some(i),
                _ => None,
            })
        };
        let mut out = Vec::new();
        for index in table.indexes.values() {
            if let Some(shape) = self.dialect.index_shape(index) {
                out.push(ShapedIndex {
                    name: index.name.clone(),
                    shape,
                    constraint: false,
                    created_at: created_index(&index.name),
                });
            }
        }
        for c in table.constraints.values() {
            if !matches!(c.kind, ConstraintKind::PrimaryKey | ConstraintKind::Unique) {
                continue;
            }
            if let Some(keys) = self.dialect.constraint_columns(c) {
                out.push(ShapedIndex {
                    name: c.name.clone(),
                    shape: IndexShape {
                        method: "btree".into(),
                        unique: true,
                        keys,
                        include: Vec::new(),
                        predicate: None,
                    },
                    constraint: true,
                    created_at: created_constraint(&c.name),
                });
            }
        }
        out
    }

    /// Desired tables that the plan creates or changes an index or constraint on.
    fn tables_with_new_indexes(&self) -> Vec<&Table> {
        let names: BTreeSet<&QualifiedName> = self
            .changes()
            .filter_map(|(_, c)| match c {
                Change::CreateIndex { table, .. } | Change::AddConstraint { table, .. } => Some(table),
                _ => None,
            })
            .collect();
        names.into_iter().filter_map(|n| self.desired.table(n)).collect()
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
        id: "D005",
        name: "lossy-type-change",
        category: Category::Destructive,
        default_severity: Severity::Critical,
        summary: "Changes a column type with a cast that can truncate or round existing values.",
        covered_by_allow_destructive: false,
        check: d005_lossy_type_change,
    },
    Rule {
        id: "L001",
        name: "table-rewrite-type-change",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "Changes a column type in a way that rewrites the table under an ACCESS EXCLUSIVE lock.",
        covered_by_allow_destructive: false,
        check: l001_table_rewrite_type_change,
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
        id: "L006",
        name: "volatile-default-rewrite",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "Adds a column with a volatile default to an existing table, which rewrites it.",
        covered_by_allow_destructive: false,
        check: l006_volatile_default,
    },
    Rule {
        id: "L007",
        name: "add-generated-column",
        category: Category::Locking,
        default_severity: Severity::High,
        summary:
            "Adds an identity, serial or stored generated column to an existing table, which rewrites it.",
        covered_by_allow_destructive: false,
        check: l007_add_generated_column,
    },
    Rule {
        id: "L008",
        name: "index-replace-window",
        category: Category::Locking,
        default_severity: Severity::High,
        summary:
            "Drops and re-creates an index in one transaction, blocking all access to the table meanwhile.",
        covered_by_allow_destructive: false,
        check: l008_index_replace_window,
    },
    Rule {
        id: "L009",
        name: "invalid-index",
        category: Category::Locking,
        default_severity: Severity::High,
        summary: "An index left invalid by a failed concurrent build; the plan drops it and rebuilds it under lock.",
        covered_by_allow_destructive: false,
        check: l009_invalid_index,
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
        id: "C004",
        name: "enum-value-same-tx",
        category: Category::Compatibility,
        default_severity: Severity::High,
        summary: "Uses a new enum value in the same plan that adds it; Postgres rejects that.",
        covered_by_allow_destructive: false,
        check: c004_enum_value_same_tx,
    },
    Rule {
        id: "C005",
        name: "probable-rename",
        category: Category::Compatibility,
        default_severity: Severity::Medium,
        summary:
            "A dropped and a created table or column look alike: probably a rename, applied as drop + create.",
        covered_by_allow_destructive: false,
        check: c005_probable_rename,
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
        id: "C007",
        name: "type-change-may-fail",
        category: Category::Compatibility,
        default_severity: Severity::High,
        summary: "Changes a column type with a cast that can reject existing values, failing the apply.",
        covered_by_allow_destructive: false,
        check: c007_type_change_may_fail,
    },
    Rule {
        id: "P001",
        name: "fk-without-index",
        category: Category::Performance,
        default_severity: Severity::Low,
        summary: "A new foreign key has no index on its columns; deletes on the parent scan this table.",
        covered_by_allow_destructive: false,
        check: p001_fk_without_index,
    },
    Rule {
        id: "P002",
        name: "missing-primary-key",
        category: Category::Performance,
        default_severity: Severity::Low,
        summary: "A new table has no primary key.",
        covered_by_allow_destructive: false,
        check: p002_missing_primary_key,
    },
    Rule {
        id: "P003",
        name: "redundant-index",
        category: Category::Performance,
        default_severity: Severity::Low,
        summary: "An index is a leading prefix of another index; it costs writes and rarely helps reads.",
        covered_by_allow_destructive: false,
        check: p003_redundant_index,
    },
    Rule {
        id: "P004",
        name: "duplicate-index",
        category: Category::Performance,
        default_severity: Severity::Medium,
        summary: "Two indexes (or an index and a constraint) have the same keys.",
        covered_by_allow_destructive: false,
        check: p004_duplicate_index,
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
            if ctx.existing(table) && !ctx.concurrent(table, &index.name) {
                out.push(Draft {
                    step: Some(i),
                    object: member(table, &index.name),
                    message: format!(
                        "CREATE INDEX {} blocks writes to {table} until the index is built",
                        index.name
                    ),
                    hint: Some(
                        "create it beforehand with CREATE INDEX CONCURRENTLY (same name and definition, outside a transaction), or in a migration that starts with `-- ecliptra:txmode none`; ecliptra then sees it as in sync".into(),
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
        if recreated || !index.valid || ctx.table_dropped(table) {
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

fn d005_lossy_type_change(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AlterColumnType { table, column, from, to } = c else { continue };
        if ctx.dialect.assess(c).lossy {
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!(
                    "changing {table}.{column} from {from} to {to} can truncate or round existing values without an error"
                ),
                hint: Some(format!(
                    "check that every value fits {to} first, or add a new column, copy and verify the data, then switch over"
                )),
            });
        }
    }
}

fn l001_table_rewrite_type_change(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AlterColumnType { table, column, from, to } = c else { continue };
        if ctx.dialect.assess(c).rewrites_table {
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!(
                    "changing {table}.{column} from {from} to {to} rewrites the whole table and its indexes under an ACCESS EXCLUSIVE lock"
                ),
                hint: Some(
                    "add a new column, backfill it in batches, switch the application over, then drop the old column"
                        .into(),
                ),
            });
        }
    }
}

fn l006_volatile_default(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AddColumn { table, column } = c else { continue };
        let Some(default) = &column.default else { continue };
        if ctx.existing(table) && ctx.dialect.assess(c).volatile_default {
            out.push(Draft {
                step: Some(i),
                object: member(table, &column.name),
                message: format!(
                    "the default {default} of new column {table}.{} is evaluated for every existing row, which rewrites {table} under an ACCESS EXCLUSIVE lock",
                    column.name
                ),
                hint: Some(
                    "add the column without a default (or with a constant one), backfill it in batches, then set the default"
                        .into(),
                ),
            });
        }
    }
}

fn generates_values(column: &Column) -> bool {
    column.identity.is_some()
        || column.serial
        || column.generated.as_deref().is_some_and(|g| !g.ends_with("VIRTUAL"))
}

fn l007_add_generated_column(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AddColumn { table, column } = c else { continue };
        if ctx.existing(table) && generates_values(column) {
            out.push(Draft {
                step: Some(i),
                object: member(table, &column.name),
                message: format!(
                    "adding {table}.{} computes a value for every existing row, which rewrites {table} under an ACCESS EXCLUSIVE lock",
                    column.name
                ),
                hint: Some(
                    "add a plain column, backfill it in batches, then attach the identity or default to it".into(),
                ),
            });
        }
    }
}

fn l008_index_replace_window(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::DropIndex { table, index } = c else { continue };
        let recreated = ctx.any_change(
            |c| matches!(c, Change::CreateIndex { table: t, index: x } if t == table && x.name == index.name),
        );
        if recreated && index.valid && ctx.existing(table) && !ctx.concurrent(table, &index.name) {
            out.push(Draft {
                step: Some(i),
                object: member(table, &index.name),
                message: format!(
                    "DROP INDEX {} takes an ACCESS EXCLUSIVE lock on {table} that the transaction holds while the new definition is built: reads and writes wait for the whole rebuild",
                    index.name
                ),
                hint: Some(
                    "build the new definition under a new name with CREATE INDEX CONCURRENTLY, drop the old one with DROP INDEX CONCURRENTLY, and use the new name in the desired schema".into(),
                ),
            });
        }
    }
}

/// Reported instead of L008 and P005 for an invalid index: it serves no queries, so dropping
/// it loses nothing, but it is still a sign of a failed (or running) concurrent build.
fn l009_invalid_index(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::DropIndex { table, index } = c else { continue };
        if index.valid || ctx.table_dropped(table) {
            continue;
        }
        let recreated = ctx.any_change(
            |c| matches!(c, Change::CreateIndex { table: t, index: x } if t == table && x.name == index.name),
        );
        let qualified = format!("{}.{}", table.schema, index.name);
        let (what, hint) = if recreated {
            (
                "drops it and builds it again",
                format!(
                    "if a concurrent build is still running, let it finish; otherwise run DROP INDEX CONCURRENTLY {qualified} and CREATE INDEX CONCURRENTLY by hand, and ecliptra then sees it as in sync"
                ),
            )
        } else {
            (
                "drops it",
                format!(
                    "if a concurrent build is still running, let it finish first; DROP INDEX CONCURRENTLY {qualified} avoids the lock"
                ),
            )
        };
        out.push(Draft {
            step: Some(i),
            object: member(table, &index.name),
            message: format!(
                "index {} on {table} is invalid (a concurrent build failed or is still running): it serves no queries but is still updated on writes, and a unique one still rejects duplicates; the plan {what}",
                index.name
            ),
            hint: Some(hint),
        });
    }
}

/// Every expression the plan's DDL evaluates: defaults, constraint and index definitions.
fn plan_expressions<'a>(ctx: &'a AnalysisContext<'a>) -> Vec<(usize, &'a str)> {
    let mut out: Vec<(usize, &str)> = Vec::new();
    for (i, c) in ctx.changes() {
        match c {
            Change::SetDefault { default, .. } => out.push((i, default)),
            Change::AddColumn { column, .. } => {
                out.extend(column.default.as_deref().map(|d| (i, d)));
                out.extend(column.generated.as_deref().map(|g| (i, g)));
            }
            Change::CreateTable { table } => {
                for col in &table.columns {
                    out.extend(col.default.as_deref().map(|d| (i, d)));
                    out.extend(col.generated.as_deref().map(|g| (i, g)));
                }
                out.extend(table.constraints.values().map(|k| (i, k.definition.as_str())));
            }
            Change::AddConstraint { constraint, .. } => out.push((i, &constraint.definition)),
            Change::CreateIndex { index, .. } => out.push((i, &index.definition)),
            _ => {}
        }
    }
    out
}

fn c004_enum_value_same_tx(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    let expressions = plan_expressions(ctx);
    for (_, c) in ctx.changes() {
        let Change::AddEnumValue { name, value, .. } = c else { continue };
        // Engines print enum literals as '<value>'::<type>.
        let literal = format!("'{}'::", value.replace('\'', "''"));
        for (step, expr) in &expressions {
            if expr.contains(&literal) && expr.contains(&name.name) {
                out.push(Draft {
                    step: Some(*step),
                    object: name.to_string(),
                    message: format!(
                        "uses the enum value '{value}' of {name} in the same transaction that adds it; Postgres refuses that and the apply fails"
                    ),
                    hint: Some(
                        "apply in two steps: first only the new enum value, then the change that uses it".into(),
                    ),
                });
            }
        }
    }
}

fn column_signature(t: &Table) -> BTreeSet<(&str, &str)> {
    t.columns.iter().map(|c| (c.name.as_str(), c.data_type.as_str())).collect()
}

fn c005_probable_rename(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    // Tables: same schema and exactly the same columns.
    let created: Vec<&Table> = ctx
        .changes()
        .filter_map(|(_, c)| match c {
            Change::CreateTable { table } => ctx.desired.table(&table.name).or(Some(table)),
            _ => None,
        })
        .collect();
    let mut used_tables = BTreeSet::new();
    for (i, c) in ctx.changes() {
        let Change::DropTable { name } = c else { continue };
        let Some(old) = ctx.current.table(name) else { continue };
        let candidate = created.iter().find(|new| {
            new.name.schema == name.schema
                && !used_tables.contains(&new.name)
                && !old.columns.is_empty()
                && column_signature(new) == column_signature(old)
        });
        if let Some(new) = candidate {
            used_tables.insert(new.name.clone());
            out.push(Draft {
                step: Some(i),
                object: name.to_string(),
                message: format!(
                    "{name} is dropped and {} created with the same columns; if it is a rename, all rows are lost",
                    new.name
                ),
                hint: Some(format!("run ALTER TABLE {name} RENAME TO {} by hand before applying", new.name.name)),
            });
        }
    }
    // Columns: on one table, a dropped and an added column of the same type.
    let mut used_columns = BTreeSet::new();
    for (i, c) in ctx.changes() {
        let Change::DropColumn { table, column } = c else { continue };
        let Some(old) = ctx.current.table(table).and_then(|t| t.column(column)) else { continue };
        let added = ctx.changes().find_map(|(_, c)| match c {
            Change::AddColumn { table: t, column: new }
                if t == table
                    && new.data_type == old.data_type
                    && !used_columns.contains(&(t.clone(), new.name.clone())) =>
            {
                Some(new)
            }
            _ => None,
        });
        if let Some(new) = added {
            used_columns.insert((table.clone(), new.name.clone()));
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!(
                    "{table}.{column} is dropped and {table}.{} added with the same type ({}); if it is a rename, the column's data is lost",
                    new.name, new.data_type
                ),
                hint: Some(format!(
                    "run ALTER TABLE {table} RENAME COLUMN {column} TO {} by hand before applying",
                    new.name
                )),
            });
        }
    }
}

fn c007_type_change_may_fail(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AlterColumnType { table, column, from, to } = c else { continue };
        let traits = ctx.dialect.assess(c);
        // A lossy cast is already reported, more severely, by D005.
        if traits.may_fail && !traits.lossy {
            out.push(Draft {
                step: Some(i),
                object: member(table, column),
                message: format!(
                    "converting {table}.{column} from {from} to {to} fails, and the apply rolls back, if any existing value doesn't convert"
                ),
                hint: Some(format!("check that every value converts to {to} before applying")),
            });
        }
    }
}

fn covers(keys: &[String], columns: &[String]) -> bool {
    keys.len() >= columns.len() && {
        let lead: BTreeSet<&String> = keys[..columns.len()].iter().collect();
        lead == columns.iter().collect()
    }
}

fn p001_fk_without_index(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::AddConstraint { table, constraint } = c else { continue };
        if constraint.kind != ConstraintKind::ForeignKey {
            continue;
        }
        let (Some(columns), Some(desired)) =
            (ctx.dialect.constraint_columns(constraint), ctx.desired.table(table))
        else {
            continue;
        };
        let covered = ctx.shaped_indexes(desired).iter().any(|ix| {
            ix.shape.method == "btree" && ix.shape.predicate.is_none() && covers(&ix.shape.keys, &columns)
        });
        if !covered {
            out.push(Draft {
                step: Some(i),
                object: member(table, &constraint.name),
                message: format!(
                    "no index on {table} ({}) backs foreign key {}; deleting or updating a referenced row scans {table}",
                    columns.join(", "),
                    constraint.name
                ),
                hint: Some(format!(
                    "add CREATE INDEX ON {table} ({}) to the desired schema",
                    columns.join(", ")
                )),
            });
        }
    }
}

fn p002_missing_primary_key(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for (i, c) in ctx.changes() {
        let Change::CreateTable { table } = c else { continue };
        let t = ctx.desired.table(&table.name).unwrap_or(table);
        if !t.constraints.values().any(|k| k.kind == ConstraintKind::PrimaryKey) {
            out.push(Draft {
                step: Some(i),
                object: table.name.to_string(),
                message: format!(
                    "{} has no primary key; logical replication, many tools and row-level updates need one",
                    table.name
                ),
                hint: Some("add a primary key, for example an identity column".into()),
            });
        }
    }
}

/// Which of two equivalent indexes is the one to drop: the plain index rather than a
/// constraint, the non-unique one, the one this plan creates, then the later name.
fn pick_droppable<'a>(a: &'a ShapedIndex, b: &'a ShapedIndex) -> &'a ShapedIndex {
    let rank = |x: &ShapedIndex| (!x.constraint, !x.shape.unique, x.created_at.is_some(), x.name.clone());
    if rank(a) >= rank(b) {
        a
    } else {
        b
    }
}

fn same_shape(a: &IndexShape, b: &IndexShape) -> bool {
    a.method == b.method && a.keys == b.keys && a.include == b.include && a.predicate == b.predicate
}

fn p003_redundant_index(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for table in ctx.tables_with_new_indexes() {
        let shaped = ctx.shaped_indexes(table);
        for short in shaped.iter().filter(|x| !x.constraint && !x.shape.unique && x.shape.method == "btree") {
            let wider = shaped.iter().find(|long| {
                long.name != short.name
                    && long.shape.method == "btree"
                    && long.shape.predicate == short.shape.predicate
                    && long.shape.keys.len() > short.shape.keys.len()
                    && long.shape.keys.starts_with(&short.shape.keys)
                    && (short.created_at.is_some() || long.created_at.is_some())
            });
            if let Some(long) = wider {
                out.push(Draft {
                    step: short.created_at.or(long.created_at),
                    object: member(&table.name, &short.name),
                    message: format!(
                        "index {} ({}) is a leading prefix of {} ({}), which serves the same lookups",
                        short.name,
                        short.shape.keys.join(", "),
                        long.name,
                        long.shape.keys.join(", ")
                    ),
                    hint: Some(format!("drop {} from the desired schema", short.name)),
                });
            }
        }
    }
}

fn p004_duplicate_index(ctx: &AnalysisContext, out: &mut Vec<Draft>) {
    for table in ctx.tables_with_new_indexes() {
        let shaped = ctx.shaped_indexes(table);
        let mut reported = BTreeSet::new();
        for (n, a) in shaped.iter().enumerate() {
            for b in &shaped[n + 1..] {
                if !same_shape(&a.shape, &b.shape) || (a.created_at.is_none() && b.created_at.is_none()) {
                    continue;
                }
                let drop = pick_droppable(a, b);
                let keep = if std::ptr::eq(drop, a) { b } else { a };
                if drop.constraint || !reported.insert(drop.name.clone()) {
                    continue;
                }
                out.push(Draft {
                    step: drop.created_at.or(keep.created_at),
                    object: member(&table.name, &drop.name),
                    message: format!(
                        "index {} has the same keys ({}) as {} {}",
                        drop.name,
                        drop.shape.keys.join(", "),
                        if keep.constraint { "constraint" } else { "index" },
                        keep.name
                    ),
                    hint: Some(format!("drop {} from the desired schema", drop.name)),
                });
            }
        }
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
                    concurrent: false,
                })
                .collect(),
        }
    }

    /// A dialect with fixed answers: `traits` for every type change and added column, and a
    /// minimal reader for `... USING method (a, b)` and `KIND (a, b)` definitions.
    struct TestDialect {
        traits: ChangeTraits,
    }

    impl Dialect for TestDialect {
        fn render(&self, _: &Change) -> Vec<String> {
            vec![]
        }

        fn render_database(&self, _: &Database) -> String {
            String::new()
        }

        fn assess(&self, change: &Change) -> ChangeTraits {
            match change {
                Change::AlterColumnType { .. } | Change::AddColumn { .. } => self.traits,
                _ => ChangeTraits::default(),
            }
        }

        fn index_shape(&self, index: &Index) -> Option<IndexShape> {
            let d = &index.definition;
            let after = &d[d.find(" USING ")? + 7..];
            let (method, rest) = after.split_once(' ')?;
            let keys = rest.trim_start_matches('(').split(')').next()?;
            Some(IndexShape {
                method: method.into(),
                unique: d.starts_with("CREATE UNIQUE"),
                keys: keys.split(", ").map(String::from).collect(),
                include: vec![],
                predicate: d.split_once(" WHERE ").map(|(_, p)| p.to_string()),
            })
        }

        fn constraint_columns(&self, c: &Constraint) -> Option<Vec<String>> {
            let cols = c.definition.split_once('(')?.1.split(')').next()?;
            Some(cols.split(", ").map(String::from).collect())
        }
    }

    fn run(current: &Database, changes: Vec<Change>, cfg: &AnalysisConfig) -> Report {
        run_with(current, &Database::default(), ChangeTraits::default(), changes, cfg)
    }

    fn run_with(
        current: &Database,
        desired: &Database,
        traits: ChangeTraits,
        changes: Vec<Change>,
        cfg: &AnalysisConfig,
    ) -> Report {
        let plan = plan(changes);
        let dialect = TestDialect { traits };
        let ctx = AnalysisContext {
            current,
            desired,
            plan: &plan,
            dialect: &dialect,
            concurrent_indexes: BTreeSet::new(),
        };
        analyze(&ctx, cfg)
    }

    fn ids(r: &Report) -> Vec<&'static str> {
        r.findings.iter().map(|f| f.rule).collect()
    }

    fn index(name: &str) -> Index {
        Index::new(name, format!("CREATE INDEX {name} ON public.t USING btree (id)"))
    }

    fn constraint(name: &str, kind: ConstraintKind, definition: &str) -> Constraint {
        Constraint { name: name.into(), kind, definition: definition.into(), references: None }
    }

    fn existing() -> Database {
        db(vec![table("t")])
    }

    fn idx_on(table: &str, name: &str, cols: &str) -> Index {
        Index::new(name, format!("CREATE INDEX {name} ON public.{table} USING btree ({cols})"))
    }

    fn type_change() -> Change {
        Change::AlterColumnType { table: qn("t"), column: "id".into(), from: "a".into(), to: "b".into() }
    }

    #[test]
    fn type_change_rules_follow_the_dialect() {
        let t = |rewrites_table, lossy, may_fail| ChangeTraits {
            rewrites_table,
            lossy,
            may_fail,
            ..Default::default()
        };
        let cfg = AnalysisConfig::default();
        let ids_for =
            |traits| ids(&run_with(&existing(), &Database::default(), traits, vec![type_change()], &cfg));
        assert!(ids_for(t(false, false, false)).is_empty());
        assert_eq!(ids_for(t(true, false, false)), ["L001"]);
        assert_eq!(ids_for(t(true, false, true)), ["L001", "C007"]);
        // Lossy is reported by D005 alone, not also as "may fail".
        assert_eq!(ids_for(t(true, true, true)), ["D005", "L001"]);
        // The conservative default reports a rewrite that may fail.
        let conservative = ChangeTraits::conservative(&type_change());
        assert!(conservative.rewrites_table && conservative.may_fail && !conservative.lossy);
    }

    #[test]
    fn columns_that_rewrite_the_table() {
        let volatile = ChangeTraits { volatile_default: true, rewrites_table: true, ..Default::default() };
        let mut uuid = Column::new("token", "uuid");
        uuid.default = Some("gen_random_uuid()".into());
        let add = |table: &str, column: Column| Change::AddColumn { table: qn(table), column };
        let cfg = AnalysisConfig::default();
        let r = run_with(&existing(), &Database::default(), volatile, vec![add("t", uuid.clone())], &cfg);
        assert_eq!(ids(&r), ["L006"]);
        let r = run_with(&existing(), &Database::default(), volatile, vec![add("new_table", uuid)], &cfg);
        assert!(r.is_empty());

        let mut identity = Column::new("n", "bigint");
        identity.identity = Some(Identity::Always);
        let mut serial = Column::new("s", "integer");
        serial.serial = true;
        let mut stored = Column::new("g", "integer");
        stored.generated = Some("((id * 2)) STORED".into());
        let mut virt = Column::new("v", "integer");
        virt.generated = Some("((id * 2)) VIRTUAL".into());
        let r = run(
            &existing(),
            [identity, serial, stored, virt].into_iter().map(|c| add("t", c)).collect(),
            &cfg,
        );
        assert_eq!(ids(&r), ["L007", "L007", "L007"]);
    }

    #[test]
    fn index_replacement_holds_an_exclusive_lock() {
        let r = run(
            &existing(),
            vec![
                Change::DropIndex { table: qn("t"), index: index("i") },
                Change::CreateIndex { table: qn("t"), index: index("i") },
            ],
            &AnalysisConfig::default(),
        );
        assert_eq!(ids(&r), ["L008", "L002"]);
    }

    #[test]
    fn invalid_indexes_are_reported_once() {
        let mut invalid = index("i");
        invalid.valid = false;
        let cfg = AnalysisConfig::default();
        let r = run(
            &existing(),
            vec![
                Change::DropIndex { table: qn("t"), index: invalid.clone() },
                Change::CreateIndex { table: qn("t"), index: index("i") },
            ],
            &cfg,
        );
        // L009 replaces L008; the rebuild itself still blocks writes (L002).
        assert_eq!(ids(&r), ["L009", "L002"]);
        assert!(r.findings[0].message.contains("builds it again"), "{}", r.findings[0].message);

        // Dropped for good: L009 replaces P005.
        let r = run(&existing(), vec![Change::DropIndex { table: qn("t"), index: invalid.clone() }], &cfg);
        assert_eq!(ids(&r), ["L009"]);

        // Its table is dropped anyway: nothing to say about the index.
        let r = run(
            &existing(),
            vec![Change::DropIndex { table: qn("t"), index: invalid }, Change::DropTable { name: qn("t") }],
            &cfg,
        );
        assert!(!ids(&r).contains(&"L009"));
    }

    #[test]
    fn new_enum_values_cannot_be_used_in_the_same_plan() {
        let add_value = Change::AddEnumValue {
            name: qn("status"),
            value: "shipped".into(),
            position: crate::diff::EnumPosition::End,
        };
        let set_default = Change::SetDefault {
            table: qn("t"),
            column: "s".into(),
            default: "'shipped'::public.status".into(),
        };
        let other_default = Change::SetDefault {
            table: qn("t"),
            column: "s".into(),
            default: "'paid'::public.status".into(),
        };
        let r = run(&existing(), vec![add_value.clone(), set_default], &AnalysisConfig::default());
        assert_eq!(ids(&r), ["C004"]);
        assert_eq!(r.findings[0].step, Some(1));
        let r = run(&existing(), vec![add_value, other_default], &AnalysisConfig::default());
        assert!(r.is_empty());
    }

    #[test]
    fn renames_are_detected() {
        let mut old = table("customers");
        old.columns.push(Column::new("full_name", "text"));
        let mut new = table("clients");
        new.columns.push(Column::new("full_name", "text"));
        let mut other = table("invoices");
        other.columns.push(Column::new("total", "numeric"));
        let current = db(vec![old.clone(), table("t")]);
        let mut t = table("t");
        t.columns.push(Column::new("name", "text"));
        let current = {
            let mut c = current;
            c.schemas.get_mut("public").unwrap().tables.insert("t".into(), t);
            c
        };
        let r = run(
            &current,
            vec![
                Change::CreateTable { table: other },
                Change::CreateTable { table: new },
                Change::DropColumn { table: qn("t"), column: "name".into() },
                Change::AddColumn { table: qn("t"), column: Column::new("display_name", "text") },
                Change::AddColumn { table: qn("t"), column: Column::new("age", "integer") },
                Change::DropTable { name: qn("customers") },
            ],
            &AnalysisConfig::default(),
        );
        let renames: Vec<&str> =
            r.findings.iter().filter(|f| f.rule == "C005").map(|f| f.message.as_str()).collect();
        assert_eq!(renames.len(), 2, "{renames:?}");
        assert!(renames[0].contains("public.t.name is dropped and public.t.display_name added"));
        assert!(renames[1].contains("public.customers is dropped and public.clients created"));
        assert!(r
            .findings
            .iter()
            .any(|f| f.rule == "C005" && f.hint.as_deref().unwrap().contains("RENAME TO clients")));
    }

    fn orders(indexes: &[(&str, &str)], constraints: &[(&str, ConstraintKind, &str)]) -> Table {
        let mut t = table("orders");
        t.columns.push(Column::new("user_id", "bigint"));
        for (name, cols) in indexes {
            t.indexes.insert(name.to_string(), idx_on("orders", name, cols));
        }
        for (name, kind, def) in constraints {
            t.constraints.insert(name.to_string(), constraint(name, *kind, def));
        }
        t
    }

    const FK: (&str, ConstraintKind, &str) = (
        "orders_user_id_fkey",
        ConstraintKind::ForeignKey,
        "FOREIGN KEY (user_id) REFERENCES public.users(id)",
    );
    const PK: (&str, ConstraintKind, &str) = ("orders_pkey", ConstraintKind::PrimaryKey, "PRIMARY KEY (id)");

    fn analyze_desired(current: &Database, desired: Table, changes: Vec<Change>) -> Report {
        run_with(current, &db(vec![desired]), ChangeTraits::default(), changes, &AnalysisConfig::default())
    }

    #[test]
    fn foreign_keys_need_an_index() {
        let add_fk =
            || Change::AddConstraint { table: qn("orders"), constraint: constraint(FK.0, FK.1, FK.2) };
        let current = db(vec![orders(&[], &[PK])]);
        let r = analyze_desired(&current, orders(&[], &[PK, FK]), vec![add_fk()]);
        assert_eq!(ids(&r), ["L004", "P001"]);
        // A composite index with user_id first covers it, one with user_id second doesn't.
        let r = analyze_desired(&current, orders(&[("i", "user_id, created_at")], &[PK, FK]), vec![add_fk()]);
        assert_eq!(ids(&r), ["L004"]);
        let r = analyze_desired(&current, orders(&[("i", "created_at, user_id")], &[PK, FK]), vec![add_fk()]);
        assert_eq!(ids(&r), ["L004", "P001"]);
        // Existing foreign keys are left alone.
        let r = analyze_desired(&current, orders(&[], &[PK, FK]), vec![]);
        assert!(r.is_empty());
    }

    #[test]
    fn new_tables_need_a_primary_key() {
        let without = orders(&[], &[]);
        let r = analyze_desired(
            &Database::default(),
            without.clone(),
            vec![Change::CreateTable { table: without }],
        );
        assert_eq!(ids(&r), ["P002"]);
        let with = orders(&[], &[PK]);
        let r =
            analyze_desired(&Database::default(), with.clone(), vec![Change::CreateTable { table: with }]);
        assert!(r.is_empty());
    }

    #[test]
    fn redundant_and_duplicate_indexes() {
        let create = |name: &str, cols: &str| Change::CreateIndex {
            table: qn("orders"),
            index: idx_on("orders", name, cols),
        };
        let current = db(vec![orders(&[("by_user", "user_id")], &[PK])]);

        // A new wider index makes the existing one redundant.
        let desired = orders(&[("by_user", "user_id"), ("by_user_date", "user_id, created_at")], &[PK]);
        let r = analyze_desired(&current, desired, vec![create("by_user_date", "user_id, created_at")]);
        assert_eq!(ids(&r), ["L002", "P003"]);
        assert_eq!(r.findings[1].object, "public.orders.by_user");

        // An exact duplicate of an existing index, and of the primary key.
        let desired = orders(&[("by_user", "user_id"), ("by_user2", "user_id"), ("by_id", "id")], &[PK]);
        let r =
            analyze_desired(&current, desired, vec![create("by_user2", "user_id"), create("by_id", "id")]);
        let dups: Vec<&str> =
            r.findings.iter().filter(|f| f.rule == "P004").map(|f| f.object.as_str()).collect();
        assert_eq!(dups, ["public.orders.by_user2", "public.orders.by_id"]);
        assert!(r.findings.iter().any(|f| f.rule == "P004" && f.message.contains("constraint orders_pkey")));

        // Different predicates or methods are not duplicates; pre-existing pairs are not reported.
        let current = db(vec![orders(&[("a", "user_id"), ("b", "user_id")], &[PK])]);
        let desired = orders(&[("a", "user_id"), ("b", "user_id")], &[PK]);
        assert!(analyze_desired(&current, desired, vec![]).is_empty());
        let mut desired = orders(&[("a", "user_id")], &[PK]);
        desired.indexes.insert(
            "p".into(),
            Index::new("p", "CREATE INDEX p ON public.orders USING btree (user_id) WHERE (x)"),
        );
        let r = analyze_desired(
            &db(vec![orders(&[("a", "user_id")], &[PK])]),
            desired.clone(),
            vec![Change::CreateIndex { table: qn("orders"), index: desired.indexes["p"].clone() }],
        );
        assert_eq!(ids(&r), ["L002"]);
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
        // Exactly the rules for changes that need --allow-destructive are covered by it.
        for rule in RULES {
            let covered = ["D001", "D002", "D003", "D004"].contains(&rule.id);
            assert_eq!(rule.covered_by_allow_destructive, covered, "{}", rule.id);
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
        // No C001; the identity column is reported as a rewrite instead.
        assert_eq!(ids(&r), ["L007"], "{:?}", r.findings);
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
        assert_eq!(ids(&r), ["L008", "L002", "L004"]);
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
