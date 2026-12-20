//! Postgres facts for the plan analysis: what a type change costs, whether a default is
//! volatile, and the shape of index and constraint definitions.
//!
//! Everything works on catalog-normalized strings (`format_type`, `pg_get_expr`,
//! `pg_get_indexdef`, `pg_get_constraintdef`), which have a fixed, predictable form.
//! When a string is not understood the answer errs on the side of reporting.

use ecliptra_core::analyze::{ChangeTraits, IndexShape};
use ecliptra_core::diff::Change;
use ecliptra_core::model::{Constraint, Index};

pub fn assess(change: &Change) -> ChangeTraits {
    match change {
        Change::AlterColumnType { from, to, .. } => {
            let c = classify_type_change(from, to);
            ChangeTraits {
                rewrites_table: c.rewrite,
                lossy: c.lossy,
                may_fail: c.may_fail,
                volatile_default: false,
            }
        }
        Change::AddColumn { column, .. } => {
            let volatile = column.default.as_deref().is_some_and(is_volatile);
            ChangeTraits { rewrites_table: volatile, volatile_default: volatile, ..ChangeTraits::default() }
        }
        _ => ChangeTraits::default(),
    }
}

// ---------------------------------------------------------------------------------------
// Type changes

/// What `ALTER COLUMN ... TYPE to USING col::to` does to existing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TypeChange {
    pub rewrite: bool,
    pub lossy: bool,
    pub may_fail: bool,
}

const SAFE_IN_PLACE: TypeChange = TypeChange { rewrite: false, lossy: false, may_fail: false };
const REWRITE: TypeChange = TypeChange { rewrite: true, lossy: false, may_fail: false };
const UNKNOWN: TypeChange = TypeChange { rewrite: true, lossy: false, may_fail: true };

fn tc(rewrite: bool, lossy: bool, may_fail: bool) -> TypeChange {
    TypeChange { rewrite, lossy, may_fail }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Ty {
    /// Integer of this many bytes.
    Int(u8),
    /// `numeric(precision, scale)`, or unconstrained.
    Numeric(Option<(i64, i64)>),
    /// Floating point of this many bytes.
    Float(u8),
    Text,
    /// `character varying(n)`, or unconstrained.
    Varchar(Option<i64>),
    /// `character(n)`.
    Bpchar(i64),
    /// `timestamp` / `time`, with time zone or not, and fractional-second precision.
    Timestamp {
        tz: bool,
        precision: i64,
    },
    Time {
        tz: bool,
        precision: i64,
    },
    Date,
    Json,
    Jsonb,
    Other(String, Vec<i64>),
}

impl Ty {
    fn is_text(&self) -> bool {
        matches!(self, Ty::Text | Ty::Varchar(_) | Ty::Bpchar(_))
    }

    /// Text types without a length limit.
    fn is_unbounded_text(&self) -> bool {
        matches!(self, Ty::Text | Ty::Varchar(None))
    }
}

/// Splits `format_type` output into element type and array dimensions.
fn parse_type(s: &str) -> (Ty, usize) {
    let mut s = s.trim();
    let mut dims = 0;
    while let Some(rest) = s.strip_suffix("[]") {
        s = rest.trim_end();
        dims += 1;
    }
    let (base, mods) = match (s.find('('), s.find(')')) {
        (Some(open), Some(close)) if open < close => {
            let mods = s[open + 1..close].split(',').filter_map(|m| m.trim().parse().ok()).collect();
            (format!("{} {}", s[..open].trim(), s[close + 1..].trim()).trim().to_string(), mods)
        }
        _ => (s.to_string(), Vec::new()),
    };
    let m = |i: usize| mods.get(i).copied();
    let ty = match base.as_str() {
        "smallint" => Ty::Int(2),
        "integer" => Ty::Int(4),
        "bigint" => Ty::Int(8),
        "numeric" => Ty::Numeric(m(0).map(|p| (p, m(1).unwrap_or(0)))),
        "real" => Ty::Float(4),
        "double precision" => Ty::Float(8),
        "text" => Ty::Text,
        "character varying" => Ty::Varchar(m(0)),
        "character" => Ty::Bpchar(m(0).unwrap_or(1)),
        "timestamp with time zone" => Ty::Timestamp { tz: true, precision: m(0).unwrap_or(6) },
        "timestamp without time zone" => Ty::Timestamp { tz: false, precision: m(0).unwrap_or(6) },
        "time with time zone" => Ty::Time { tz: true, precision: m(0).unwrap_or(6) },
        "time without time zone" => Ty::Time { tz: false, precision: m(0).unwrap_or(6) },
        "date" => Ty::Date,
        "json" => Ty::Json,
        "jsonb" => Ty::Jsonb,
        _ => Ty::Other(base, mods),
    };
    (ty, dims)
}

/// Decimal digits needed for the largest value of an integer type.
fn int_digits(bytes: u8) -> i64 {
    match bytes {
        2 => 5,
        4 => 10,
        _ => 19,
    }
}

pub fn classify_type_change(from: &str, to: &str) -> TypeChange {
    let (f, fd) = parse_type(from);
    let (t, td) = parse_type(to);
    match (fd, td) {
        (0, 0) => classify(&f, &t),
        // Array element conversions always rewrite the table.
        (a, b) if a == b => TypeChange { rewrite: true, ..classify(&f, &t) },
        _ => UNKNOWN,
    }
}

fn classify(f: &Ty, t: &Ty) -> TypeChange {
    use Ty::*;
    if f == t {
        return SAFE_IN_PLACE;
    }
    match (f, t) {
        // Integers and numerics.
        (Int(a), Int(b)) => tc(true, false, b < a),
        (Int(_), Numeric(None)) => REWRITE,
        (Int(a), Numeric(Some((p, s)))) => tc(true, false, p - s < int_digits(*a)),
        // real keeps 24 bits of mantissa, double precision 53.
        (Int(a), Float(b)) => tc(true, *a == 8 || (*a == 4 && *b == 4), false),
        (Numeric(n), Int(_)) => tc(true, !matches!(n, Some((_, 0))), true),
        (Numeric(Some(_)), Numeric(None)) => SAFE_IN_PLACE,
        (Numeric(None), Numeric(Some(_))) => tc(true, true, true),
        (Numeric(Some((p1, s1))), Numeric(Some((p2, s2)))) => {
            tc(!(s1 == s2 && p2 >= p1), s2 < s1, p2 - s2 < p1 - s1)
        }
        (Numeric(_), Float(_)) => tc(true, true, false),
        (Float(_), Int(_)) => tc(true, true, true),
        (Float(_), Numeric(None)) => tc(true, false, true),
        (Float(_), Numeric(Some(_))) => tc(true, true, true),
        (Float(a), Float(b)) => tc(true, b < a, false),

        // Text. Shortening casts truncate silently because USING uses an explicit cast.
        (Bpchar(_), Text | Varchar(None)) => REWRITE,
        (_, Text | Varchar(None)) if f.is_text() => SAFE_IN_PLACE,
        (Varchar(Some(n)), Varchar(Some(m))) => tc(m < n, m < n, false),
        (Bpchar(n), Bpchar(m)) => tc(true, m < n, false),
        (Bpchar(n), Varchar(Some(m))) => tc(true, m < n, false),
        (Varchar(Some(n)), Bpchar(m)) => tc(true, m < n, false),
        (_, Varchar(Some(_)) | Bpchar(_)) if f.is_unbounded_text() => tc(true, true, false),
        // Anything prints as text; bounded text may truncate the printed form.
        (_, Text | Varchar(None)) => REWRITE,
        (_, Varchar(Some(_)) | Bpchar(_)) => tc(true, true, false),
        // Parsing text into another type can fail.
        (_, _) if f.is_text() => tc(true, false, true),

        // Date and time.
        (Timestamp { tz: a, precision: pa }, Timestamp { tz: b, precision: pb }) => {
            tc(a != b || pb < pa, pb < pa, false)
        }
        (Time { tz: a, precision: pa }, Time { tz: b, precision: pb }) => {
            tc(a != b || pb < pa, pb < pa, false)
        }
        (Timestamp { .. }, Date) => tc(true, true, false),
        (Timestamp { .. }, Time { .. }) => tc(true, true, false),
        (Date, Timestamp { .. }) => REWRITE,

        (Json, Jsonb) | (Jsonb, Json) => REWRITE,
        _ => UNKNOWN,
    }
}

// ---------------------------------------------------------------------------------------
// Volatility of default expressions

/// Functions (and type names that appear with a parenthesis in casts) known not to be
/// volatile. Every other function call is assumed volatile.
const NON_VOLATILE: &[&str] = &[
    // type names in casts, e.g. 'x'::character varying(10)
    "bit",
    "char",
    "character",
    "decimal",
    "float",
    "interval",
    "numeric",
    "time",
    "timestamp",
    "varchar",
    "varying",
    // common stable and immutable functions
    "abs",
    "array",
    "btrim",
    "ceil",
    "ceiling",
    "char_length",
    "coalesce",
    "concat",
    "concat_ws",
    "current_schema",
    "current_setting",
    "date_part",
    "date_trunc",
    "floor",
    "greatest",
    "json_build_array",
    "json_build_object",
    "jsonb_build_array",
    "jsonb_build_object",
    "least",
    "length",
    "lower",
    "ltrim",
    "make_date",
    "make_interval",
    "make_time",
    "make_timestamp",
    "make_timestamptz",
    "md5",
    "now",
    "nullif",
    "round",
    "row",
    "rtrim",
    "statement_timestamp",
    "timezone",
    "to_char",
    "to_date",
    "to_json",
    "to_jsonb",
    "to_number",
    "to_timestamp",
    "transaction_timestamp",
    "trim",
    "upper",
];

/// True when `expr` (a normalized default) may call a volatile function.
pub fn is_volatile(expr: &str) -> bool {
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0;
    let mut word = String::new();
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' => {
                // String literal; '' is an escaped quote.
                i += 1;
                while i < chars.len() {
                    if chars[i] == '\'' {
                        if chars.get(i + 1) == Some(&'\'') {
                            i += 1;
                        } else {
                            break;
                        }
                    }
                    i += 1;
                }
                word.clear();
            }
            '"' => {
                i += 1;
                while i < chars.len() && chars[i] != '"' {
                    word.push(chars[i]);
                    i += 1;
                }
            }
            c if c.is_alphanumeric() || c == '_' || c == '$' || c == '.' => word.push(c),
            '(' => {
                let name = word.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
                if !name.is_empty()
                    && !name.chars().all(|c| c.is_ascii_digit())
                    && !NON_VOLATILE.contains(&name.as_str())
                {
                    return true;
                }
                word.clear();
            }
            ' ' => {}
            _ => word.clear(),
        }
        if c == ' ' && i + 1 < chars.len() && chars[i + 1] != '(' {
            word.clear();
        }
        i += 1;
    }
    false
}

// ---------------------------------------------------------------------------------------
// Index and constraint definitions

/// Returns the contents of the parenthesized group starting at `open` (which must be `(`)
/// and the index just after its closing parenthesis.
fn group(s: &str, open: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open) != Some(&b'(') {
        return None;
    }
    let (mut depth, mut quote) = (0usize, None::<u8>);
    for (i, &b) in bytes.iter().enumerate().skip(open) {
        match (quote, b) {
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b'\'' | b'"') => quote = Some(b),
            (None, b'(') => depth += 1,
            (None, b')') => {
                depth -= 1;
                if depth == 0 {
                    return Some((&s[open + 1..i], i + 1));
                }
            }
            _ => {}
        }
    }
    None
}

/// Splits on top-level commas.
fn split_list(s: &str) -> Vec<String> {
    let (mut out, mut cur, mut depth, mut quote) = (Vec::new(), String::new(), 0i32, None::<char>);
    for c in s.chars() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '\'' | '"') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => depth -= 1,
            (None, ',') if depth == 0 => {
                out.push(cur.trim().to_string());
                cur.clear();
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// Drops the sort options of an index key: `created_at DESC NULLS LAST` -> `created_at`.
fn strip_ordering(key: &str) -> String {
    let mut k = key.trim();
    loop {
        let before = k;
        for suffix in [" DESC", " ASC", " NULLS FIRST", " NULLS LAST"] {
            if let Some(rest) = k.strip_suffix(suffix) {
                k = rest.trim_end();
            }
        }
        if k == before {
            return k.to_string();
        }
    }
}

/// Reads `CREATE [UNIQUE] INDEX name ON [ONLY] tbl USING method (keys) [INCLUDE (...)]
/// [NULLS NOT DISTINCT] [WITH (...)] [TABLESPACE x] [WHERE predicate]`.
pub fn index_shape(index: &Index) -> Option<IndexShape> {
    let def = index.definition.as_str();
    let unique = def.starts_with("CREATE UNIQUE INDEX");
    let using = def.find(" USING ")? + " USING ".len();
    let method_end = using + def[using..].find(' ')?;
    let method = def[using..method_end].to_string();
    let (keys, after) = group(def, method_end + 1)?;
    let mut rest = &def[after..];
    let mut include = Vec::new();
    if let Some(r) = rest.strip_prefix(" INCLUDE ") {
        let (inc, after) = group(r, 0)?;
        include = split_list(inc);
        rest = &r[after..];
    }
    let predicate = rest.find(" WHERE ").map(|i| rest[i + " WHERE ".len()..].trim().to_string());
    Some(IndexShape {
        method,
        unique,
        keys: split_list(keys).iter().map(|k| strip_ordering(k)).collect(),
        include,
        predicate,
    })
}

/// Key columns of `PRIMARY KEY (...)`, `UNIQUE [NULLS NOT DISTINCT] (...)` and
/// `FOREIGN KEY (...) REFERENCES ...`.
pub fn constraint_columns(constraint: &Constraint) -> Option<Vec<String>> {
    let def = constraint.definition.as_str();
    let prefix_end = ["PRIMARY KEY ", "UNIQUE NULLS NOT DISTINCT ", "UNIQUE ", "FOREIGN KEY "]
        .iter()
        .find_map(|p| def.strip_prefix(p).map(|_| p.len()))?;
    let (cols, _) = group(def, prefix_end)?;
    Some(split_list(cols))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ecliptra_core::model::ConstraintKind;

    fn c(from: &str, to: &str) -> (bool, bool, bool) {
        let t = classify_type_change(from, to);
        (t.rewrite, t.lossy, t.may_fail)
    }

    #[test]
    fn rewrite_free_type_changes() {
        for (from, to) in [
            ("character varying(10)", "character varying(20)"),
            ("character varying(10)", "character varying"),
            ("character varying(10)", "text"),
            ("text", "character varying"),
            ("numeric(10,2)", "numeric(12,2)"),
            ("numeric(10,2)", "numeric"),
            ("timestamp(3) with time zone", "timestamp with time zone"),
        ] {
            assert_eq!(c(from, to), (false, false, false), "{from} -> {to}");
        }
    }

    #[test]
    fn widening_rewrites_but_keeps_data() {
        for (from, to) in [
            ("integer", "bigint"),
            ("smallint", "integer"),
            ("integer", "numeric"),
            ("integer", "double precision"),
            ("real", "double precision"),
            ("integer", "text"),
            ("uuid", "text"),
            ("json", "jsonb"),
            ("date", "timestamp with time zone"),
            ("character(5)", "text"),
            ("timestamp without time zone", "timestamp with time zone"),
            ("integer[]", "bigint[]"),
        ] {
            assert_eq!(c(from, to), (true, false, false), "{from} -> {to}");
        }
    }

    #[test]
    fn lossy_type_changes() {
        for (from, to) in [
            ("character varying(20)", "character varying(10)"),
            ("text", "character varying(255)"),
            ("text", "character(2)"),
            ("integer", "character varying(5)"),
            ("numeric(10,4)", "numeric(10,2)"),
            ("numeric", "integer"),
            ("double precision", "real"),
            ("bigint", "double precision"),
            ("timestamp with time zone", "date"),
            ("timestamp(6) without time zone", "timestamp(0) without time zone"),
        ] {
            assert!(c(from, to).1, "{from} -> {to} should be lossy");
        }
    }

    #[test]
    fn conversions_that_may_fail() {
        for (from, to) in [
            ("bigint", "integer"),
            ("integer", "smallint"),
            ("text", "integer"),
            ("character varying(36)", "uuid"),
            ("text", "public.status"),
            ("numeric(10,2)", "numeric(5,2)"),
            ("integer", "numeric(5,2)"),
            ("public.a", "public.b"),
            ("integer", "integer[]"),
        ] {
            let (rewrite, lossy, may_fail) = c(from, to);
            assert!(rewrite && !lossy && may_fail, "{from} -> {to}");
        }
    }

    #[test]
    fn volatility() {
        for v in [
            "gen_random_uuid()",
            "random()",
            "clock_timestamp()",
            "nextval('public.seq'::regclass)",
            "public.next_code()",
            "(random() * (10)::double precision)",
            "uuid_generate_v4()",
        ] {
            assert!(is_volatile(v), "{v} should be volatile");
        }
        for v in [
            "now()",
            "CURRENT_TIMESTAMP",
            "'new'::text",
            "0",
            "''::character varying",
            "'x'::character varying(10)",
            "'{}'::jsonb",
            "ARRAY[]::text[]",
            "'random()'::text",
            "'it''s random()'::text",
            "(now() + '1 day'::interval)",
            "lower('A'::text)",
            "'shipped'::public.order_status",
            "(0)::numeric(12,2)",
        ] {
            assert!(!is_volatile(v), "{v} should not be volatile");
        }
    }

    fn idx(def: &str) -> IndexShape {
        index_shape(&Index { name: "i".into(), definition: def.into() }).expect(def)
    }

    #[test]
    fn index_definitions() {
        let s = idx("CREATE INDEX i ON public.orders USING btree (user_id, created_at DESC NULLS LAST)");
        assert_eq!((s.method.as_str(), s.unique), ("btree", false));
        assert_eq!(s.keys, ["user_id", "created_at"]);
        assert!(s.include.is_empty() && s.predicate.is_none());

        let s = idx(
            "CREATE UNIQUE INDEX i ON ONLY public.t USING btree (lower(email), (a + b)) INCLUDE (name, \"Note\") WHERE (deleted_at IS NULL)",
        );
        assert!(s.unique);
        assert_eq!(s.keys, ["lower(email)", "(a + b)"]);
        assert_eq!(s.include, ["name", "\"Note\""]);
        assert_eq!(s.predicate.as_deref(), Some("(deleted_at IS NULL)"));

        let s = idx("CREATE INDEX i ON public.t USING gin (tags) WITH (fastupdate=off)");
        assert_eq!((s.method.as_str(), s.keys.as_slice()), ("gin", ["tags".to_string()].as_slice()));
        assert!(index_shape(&Index { name: "x".into(), definition: "garbage".into() }).is_none());
    }

    #[test]
    fn constraint_definitions() {
        let k = |kind, def: &str| {
            constraint_columns(&Constraint {
                name: "c".into(),
                kind,
                definition: def.into(),
                references: None,
            })
        };
        assert_eq!(k(ConstraintKind::PrimaryKey, "PRIMARY KEY (id)").unwrap(), ["id"]);
        assert_eq!(k(ConstraintKind::Unique, "UNIQUE NULLS NOT DISTINCT (a, b)").unwrap(), ["a", "b"]);
        assert_eq!(k(ConstraintKind::Unique, "UNIQUE (a) INCLUDE (b)").unwrap(), ["a"]);
        assert_eq!(
            k(
                ConstraintKind::ForeignKey,
                "FOREIGN KEY (user_id, \"Tenant\") REFERENCES public.users(id, tenant)"
            )
            .unwrap(),
            ["user_id", "\"Tenant\""]
        );
        assert!(k(ConstraintKind::Check, "CHECK ((a > 0))").is_none());
    }
}
