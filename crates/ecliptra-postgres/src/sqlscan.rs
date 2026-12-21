//! A small Postgres-aware scanner for hand-written SQL: it knows comments, quoted
//! identifiers, string literals and dollar quoting, which is enough to split statements and
//! recognize the few statement shapes ecliptra cares about. It is not a parser.

use ecliptra_core::model::QualifiedName;
use ecliptra_core::{Statement, StatementKind};
use std::ops::Range;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Tok {
    /// Unquoted word, lowercased.
    Word(String),
    /// Quoted identifier, exact.
    Quoted(String),
    Punct(char),
    Other,
}

/// Tokens with their byte ranges in `sql`. Comments and whitespace produce no tokens.
pub(crate) fn tokenize_spanned(sql: &str) -> Vec<(Tok, Range<usize>)> {
    let c: Vec<(usize, char)> = sql.char_indices().collect();
    let at = |i: usize| c.get(i).map(|&(_, ch)| ch);
    let offset = |i: usize| c.get(i).map_or(sql.len(), |&(o, _)| o);
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i].1;
        let start = i;
        if ch.is_whitespace() {
            i += 1;
            continue;
        } else if ch == '-' && at(i + 1) == Some('-') {
            while i < c.len() && c[i].1 != '\n' {
                i += 1;
            }
            continue;
        } else if ch == '/' && at(i + 1) == Some('*') {
            let mut depth = 0;
            while i < c.len() {
                if at(i) == Some('/') && at(i + 1) == Some('*') {
                    depth += 1;
                    i += 2;
                } else if at(i) == Some('*') && at(i + 1) == Some('/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let tok = if ch == '\'' {
            i += 1;
            while i < c.len() {
                if c[i].1 == '\'' {
                    if at(i + 1) == Some('\'') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                i += 1;
            }
            i += 1;
            Tok::Other
        } else if ch == '"' {
            let mut s = String::new();
            i += 1;
            while i < c.len() {
                if c[i].1 == '"' {
                    if at(i + 1) == Some('"') {
                        s.push('"');
                        i += 2;
                        continue;
                    }
                    break;
                }
                s.push(c[i].1);
                i += 1;
            }
            i += 1;
            Tok::Quoted(s)
        } else if ch == '$' {
            // Dollar quote: $tag$ ... $tag$ (a lone `$1` parameter is just punctuation).
            let mut j = i + 1;
            while j < c.len() && (c[j].1.is_alphanumeric() || c[j].1 == '_') {
                j += 1;
            }
            let is_tag = at(j) == Some('$') && !at(i + 1).is_some_and(|d| d.is_ascii_digit());
            if is_tag {
                let tag = &sql[offset(i)..offset(j + 1)];
                let body_start = offset(j + 1);
                i = match sql[body_start..].find(tag) {
                    Some(e) => {
                        let end = body_start + e + tag.len();
                        c.iter().position(|&(o, _)| o >= end).unwrap_or(c.len())
                    }
                    None => c.len(),
                };
            } else {
                i += 1;
            }
            Tok::Other
        } else if ch.is_alphabetic() || ch == '_' {
            let mut s = String::new();
            while i < c.len() && (c[i].1.is_alphanumeric() || c[i].1 == '_' || c[i].1 == '$') {
                s.push(c[i].1);
                i += 1;
            }
            Tok::Word(s.to_lowercase())
        } else if matches!(ch, '.' | ';' | '(' | ')' | ',' | '=') {
            i += 1;
            Tok::Punct(ch)
        } else {
            i += 1;
            Tok::Other
        };
        out.push((tok, offset(start)..offset(i).min(sql.len())));
    }
    out
}

pub(crate) fn tokenize(sql: &str) -> Vec<Tok> {
    tokenize_spanned(sql).into_iter().map(|(t, _)| t).collect()
}

pub(crate) struct Cursor<'a> {
    pub toks: &'a [Tok],
    pub pos: usize,
}

impl Cursor<'_> {
    pub fn kw(&mut self, word: &str) -> bool {
        if matches!(self.toks.get(self.pos), Some(Tok::Word(w)) if w == word) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    pub fn ident(&mut self) -> Option<String> {
        let t = match self.toks.get(self.pos)? {
            Tok::Word(w) => w.clone(),
            Tok::Quoted(q) => q.clone(),
            _ => return None,
        };
        self.pos += 1;
        Some(t)
    }

    /// `name` or `schema.name`.
    pub fn name(&mut self) -> Option<(Option<String>, String)> {
        let first = self.ident()?;
        if self.toks.get(self.pos) == Some(&Tok::Punct('.')) {
            self.pos += 1;
            Some((Some(first), self.ident()?))
        } else {
            Some((None, first))
        }
    }

    pub fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    pub fn done(&self) -> bool {
        self.pos == self.toks.len()
    }
}

/// Settings a `txmode none` migration may change for its index builds.
const SESSION_SETTINGS: &[&str] =
    &["maintenance_work_mem", "max_parallel_maintenance_workers", "statement_timeout", "lock_timeout"];

/// Splits `sql` into statements (without comments around them or the trailing `;`) and
/// classifies each one.
pub(crate) fn split_statements(sql: &str) -> Vec<Statement> {
    let toks = tokenize_spanned(sql);
    toks.split(|(t, _)| *t == Tok::Punct(';'))
        .filter(|s| !s.is_empty())
        .map(|s| {
            let text = &sql[s[0].1.start..s[s.len() - 1].1.end];
            let toks: Vec<Tok> = s.iter().map(|(t, _)| t.clone()).collect();
            Statement { sql: text.to_string(), kind: classify(&toks) }
        })
        .collect()
}

fn unsupported(reason: &str) -> StatementKind {
    StatementKind::Unsupported { reason: reason.to_string() }
}

fn classify(toks: &[Tok]) -> StatementKind {
    let mut c = Cursor { toks, pos: 0 };
    let word = |w: &str| toks.iter().any(|t| matches!(t, Tok::Word(x) if x == w));
    if c.kw("create") {
        c.kw("unique");
        if !c.kw("index") {
            let transactional = !(c.kw("database") || c.kw("tablespace"));
            return StatementKind::Other { transactional };
        }
        if !c.kw("concurrently") {
            return StatementKind::Other { transactional: true };
        }
        if c.kw("if") {
            return unsupported(
                "IF NOT EXISTS isn't allowed here: ecliptra already resumes safely, and an existing index \
                 would be taken for the one this migration builds",
            );
        }
        if c.peek() == Some(&Tok::Word("on".into())) {
            return unsupported("name the index, so that an interrupted build can be found and resumed");
        }
        let Some(index) = c.ident() else { return unsupported("expected an index name") };
        if c.peek() == Some(&Tok::Punct('.')) {
            return unsupported(
                "an index name can't be schema-qualified; it is created in its table's schema",
            );
        }
        if !c.kw("on") {
            return unsupported("expected ON <schema>.<table>");
        }
        c.kw("only");
        return match c.name() {
            Some((Some(schema), table)) => {
                StatementKind::CreateIndexConcurrently { index, table: QualifiedName::new(schema, table) }
            }
            _ => unsupported(
                "schema-qualify the table, so the index is found where it was built whatever the search_path",
            ),
        };
    }
    if c.kw("drop") {
        if !c.kw("index") {
            let transactional = !(c.kw("database") || c.kw("tablespace"));
            return StatementKind::Other { transactional };
        }
        if !c.kw("concurrently") {
            return StatementKind::Other { transactional: true };
        }
        if c.kw("if") && !c.kw("exists") {
            return unsupported("expected IF EXISTS");
        }
        let Some((schema, name)) = c.name() else { return unsupported("expected an index name") };
        if c.peek() == Some(&Tok::Punct(',')) {
            return unsupported("drop one index per statement");
        }
        if c.kw("cascade") {
            return unsupported("CASCADE can't be used with CONCURRENTLY");
        }
        c.kw("restrict");
        if !c.done() {
            return unsupported("unexpected text after the index name");
        }
        return match schema {
            Some(schema) => StatementKind::DropIndexConcurrently { index: QualifiedName::new(schema, name) },
            None => {
                unsupported("schema-qualify the index, so the right one is dropped whatever the search_path")
            }
        };
    }
    if c.kw("set") {
        if c.kw("local") {
            return StatementKind::Other { transactional: true };
        }
        c.kw("session");
        if let Some(Tok::Word(name)) = c.peek().cloned() {
            c.pos += 1;
            let assigns = c.kw("to") || c.peek() == Some(&Tok::Punct('='));
            if assigns && SESSION_SETTINGS.contains(&name.as_str()) {
                return StatementKind::SessionSetting { name };
            }
        }
        return StatementKind::Other { transactional: true };
    }
    if c.kw("reindex") {
        return StatementKind::Other { transactional: !word("concurrently") };
    }
    if c.kw("vacuum") {
        return StatementKind::Other { transactional: false };
    }
    if c.kw("alter") && c.kw("system") {
        return StatementKind::Other { transactional: false };
    }
    StatementKind::Other { transactional: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<String> {
        split_statements(sql).into_iter().map(|s| s.sql).collect()
    }

    fn kind(sql: &str) -> StatementKind {
        let mut s = split_statements(sql);
        assert_eq!(s.len(), 1, "{sql}");
        s.remove(0).kind
    }

    #[test]
    fn splits_outside_quotes_and_comments() {
        assert_eq!(
            texts(
                "-- head; comment\nSELECT 'a;b', \"x;y\" FROM t; /* c; /* nested; */ */ SELECT $$;$$ || $f$;$f$;\n\
                 CREATE FUNCTION f() RETURNS int AS $body$ BEGIN RETURN 1; END $body$ LANGUAGE plpgsql;\n\
                 SELECT $1; SELECT 'it''s; fine'\n-- trailing"
            ),
            [
                "SELECT 'a;b', \"x;y\" FROM t",
                "SELECT $$;$$ || $f$;$f$",
                "CREATE FUNCTION f() RETURNS int AS $body$ BEGIN RETURN 1; END $body$ LANGUAGE plpgsql",
                "SELECT $1",
                "SELECT 'it''s; fine'",
            ]
        );
        assert!(texts("-- only a comment\n;;").is_empty());
        assert_eq!(texts("SELECT 'é'; SELECT 1"), ["SELECT 'é'", "SELECT 1"]);
    }

    #[test]
    fn recognizes_concurrent_index_statements() {
        assert_eq!(
            kind(
                "CREATE UNIQUE INDEX CONCURRENTLY users_email_key ON public.users USING btree (lower(email))"
            ),
            StatementKind::CreateIndexConcurrently {
                index: "users_email_key".into(),
                table: QualifiedName::new("public", "users")
            }
        );
        assert_eq!(
            kind("create index concurrently \"Idx\" on only \"App\".\"Orders\" (x) where y"),
            StatementKind::CreateIndexConcurrently {
                index: "Idx".into(),
                table: QualifiedName::new("App", "Orders")
            }
        );
        assert_eq!(
            kind("DROP INDEX CONCURRENTLY IF EXISTS public.users_email_key RESTRICT"),
            StatementKind::DropIndexConcurrently { index: QualifiedName::new("public", "users_email_key") }
        );
        for (sql, reason) in [
            ("CREATE INDEX CONCURRENTLY ON public.t (x)", "name the index"),
            ("CREATE INDEX CONCURRENTLY IF NOT EXISTS i ON public.t (x)", "IF NOT EXISTS"),
            ("CREATE INDEX CONCURRENTLY i ON t (x)", "schema-qualify the table"),
            ("CREATE INDEX CONCURRENTLY s.i ON s.t (x)", "can't be schema-qualified"),
            ("DROP INDEX CONCURRENTLY i", "schema-qualify the index"),
            ("DROP INDEX CONCURRENTLY public.a, public.b", "one index per statement"),
            ("DROP INDEX CONCURRENTLY public.a CASCADE", "CASCADE"),
        ] {
            match kind(sql) {
                StatementKind::Unsupported { reason: r } => assert!(r.contains(reason), "{sql}: {r}"),
                other => panic!("{sql}: {other:?}"),
            }
        }
    }

    #[test]
    fn knows_what_cannot_run_in_a_transaction() {
        let transactional = |sql| match kind(sql) {
            StatementKind::Other { transactional } => transactional,
            other => panic!("{sql}: {other:?}"),
        };
        assert!(transactional("CREATE INDEX i ON t (x)"));
        assert!(transactional("DROP INDEX public.i"));
        assert!(transactional("REFRESH MATERIALIZED VIEW CONCURRENTLY v"));
        assert!(transactional("REINDEX INDEX i"));
        assert!(!transactional("REINDEX INDEX CONCURRENTLY i"));
        assert!(!transactional("VACUUM ANALYZE t"));
        assert!(!transactional("CREATE DATABASE x"));
        assert!(!transactional("ALTER SYSTEM SET work_mem = '1MB'"));
        assert!(transactional("SET LOCAL maintenance_work_mem = '1GB'"));
        assert!(transactional("SET search_path = public"));
        assert_eq!(
            kind("SET maintenance_work_mem TO '2GB'"),
            StatementKind::SessionSetting { name: "maintenance_work_mem".into() }
        );
        assert_eq!(
            kind("set session lock_timeout = 0"),
            StatementKind::SessionSetting { name: "lock_timeout".into() }
        );
    }
}
