//! Finds `RENAME` statements in hand-written migration SQL and carries them over to a schema
//! model, so that analyzing a migration (by diffing the schema before and after it) sees a
//! rename as a rename instead of a drop plus a create.
//!
//! Recognized: `ALTER TABLE [IF EXISTS] [ONLY] t RENAME TO n`,
//! `ALTER TABLE ... t RENAME [COLUMN] c TO n`, `ALTER TABLE ... t RENAME CONSTRAINT c TO n`
//! and `ALTER INDEX [IF EXISTS] i RENAME TO n`. Anything else is left alone.

use crate::dialect::ident;
use ecliptra_core::model::{ConstraintKind, Database, QualifiedName, Table};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    /// Unquoted word, lowercased.
    Word(String),
    /// Quoted identifier, exact.
    Quoted(String),
    Punct(char),
    Other,
}

fn tokenize(sql: &str) -> Vec<Tok> {
    let c: Vec<char> = sql.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '-' && c.get(i + 1) == Some(&'-') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
        } else if ch == '\'' {
            i += 1;
            while i < c.len() {
                if c[i] == '\'' {
                    if c.get(i + 1) == Some(&'\'') {
                        i += 1;
                    } else {
                        break;
                    }
                }
                i += 1;
            }
            i += 1;
            out.push(Tok::Other);
        } else if ch == '"' {
            let mut s = String::new();
            i += 1;
            while i < c.len() {
                if c[i] == '"' {
                    if c.get(i + 1) == Some(&'"') {
                        s.push('"');
                        i += 2;
                        continue;
                    }
                    break;
                }
                s.push(c[i]);
                i += 1;
            }
            i += 1;
            out.push(Tok::Quoted(s));
        } else if ch == '$' {
            // Dollar quote: $tag$ ... $tag$
            let start = i;
            let mut j = i + 1;
            while j < c.len() && (c[j].is_alphanumeric() || c[j] == '_') {
                j += 1;
            }
            if c.get(j) == Some(&'$') {
                let tag: String = c[start..=j].iter().collect();
                let rest: String = c[j + 1..].iter().collect();
                let end = rest
                    .find(&tag)
                    .map_or(c.len(), |e| j + 1 + rest[..e].chars().count() + tag.chars().count());
                i = end;
            } else {
                i += 1;
            }
            out.push(Tok::Other);
        } else if ch.is_alphabetic() || ch == '_' {
            let mut s = String::new();
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$') {
                s.push(c[i]);
                i += 1;
            }
            out.push(Tok::Word(s.to_lowercase()));
        } else if matches!(ch, '.' | ';' | '(' | ')' | ',') {
            out.push(Tok::Punct(ch));
            i += 1;
        } else {
            out.push(Tok::Other);
            i += 1;
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rename {
    Table { schema: Option<String>, old: String, new: String },
    Column { schema: Option<String>, table: String, old: String, new: String },
    Constraint { schema: Option<String>, table: String, old: String, new: String },
    Index { schema: Option<String>, old: String, new: String },
}

struct Cursor<'a> {
    toks: &'a [Tok],
    pos: usize,
}

impl Cursor<'_> {
    fn kw(&mut self, word: &str) -> bool {
        if matches!(self.toks.get(self.pos), Some(Tok::Word(w)) if w == word) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn ident(&mut self) -> Option<String> {
        let t = match self.toks.get(self.pos)? {
            Tok::Word(w) => w.clone(),
            Tok::Quoted(q) => q.clone(),
            _ => return None,
        };
        self.pos += 1;
        Some(t)
    }

    /// `name` or `schema.name`.
    fn name(&mut self) -> Option<(Option<String>, String)> {
        let first = self.ident()?;
        if self.toks.get(self.pos) == Some(&Tok::Punct('.')) {
            self.pos += 1;
            Some((Some(first), self.ident()?))
        } else {
            Some((None, first))
        }
    }

    fn done(&self) -> bool {
        self.pos == self.toks.len()
    }
}

fn parse_statement(toks: &[Tok]) -> Option<Rename> {
    let mut c = Cursor { toks, pos: 0 };
    if !c.kw("alter") {
        return None;
    }
    let rename = if c.kw("table") {
        if c.kw("if") && !c.kw("exists") {
            return None;
        }
        c.kw("only");
        let (schema, table) = c.name()?;
        if !c.kw("rename") {
            return None;
        }
        if c.kw("to") {
            Rename::Table { schema, old: table, new: c.ident()? }
        } else if c.kw("constraint") {
            let old = c.ident()?;
            c.kw("to").then_some(())?;
            Rename::Constraint { schema, table, old, new: c.ident()? }
        } else {
            c.kw("column");
            let old = c.ident()?;
            c.kw("to").then_some(())?;
            Rename::Column { schema, table, old, new: c.ident()? }
        }
    } else if c.kw("index") {
        if c.kw("if") && !c.kw("exists") {
            return None;
        }
        let (schema, old) = c.name()?;
        if !(c.kw("rename") && c.kw("to")) {
            return None;
        }
        Rename::Index { schema, old, new: c.ident()? }
    } else {
        return None;
    };
    c.done().then_some(rename)
}

pub fn find_renames(sql: &str) -> Vec<Rename> {
    tokenize(sql).split(|t| *t == Tok::Punct(';')).filter_map(parse_statement).collect()
}

fn qualified(n: &QualifiedName) -> String {
    format!("{}.{}", ident(&n.schema), ident(&n.name))
}

/// Replaces whole-identifier occurrences of `old` by `new` outside string literals.
fn replace_ident(text: &str, old: &str, new: &str) -> String {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$' || c == '"';
    let chars: Vec<char> = text.chars().collect();
    let pat: Vec<char> = old.chars().collect();
    let mut out = String::with_capacity(text.len());
    let (mut i, mut in_string) = (0, false);
    while i < chars.len() {
        if chars[i] == '\'' {
            in_string = !in_string;
        }
        let fits = !in_string
            && chars[i..].starts_with(&pat)
            && (i == 0 || !is_ident(chars[i - 1]))
            && chars.get(i + pat.len()).is_none_or(|&c| !is_ident(c));
        if fits {
            out.push_str(new);
            i += pat.len();
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// Applies `replace_ident` only to the parenthesized group that follows `marker`.
fn replace_in_group_after(text: &str, marker: &str, old: &str, new: &str) -> String {
    let Some(m) = text.find(marker) else { return text.to_string() };
    let start = m + marker.len();
    let Some(open) = text[start..].find('(').map(|o| start + o) else { return text.to_string() };
    let Some(close) = text[open..].find(')').map(|c| open + c) else { return text.to_string() };
    format!("{}{}{}", &text[..open], replace_ident(&text[open..=close], old, new), &text[close + 1..])
}

/// The schema holding table `name`, when `schema` is not given and exactly one has it.
fn table_schema(db: &Database, schema: &Option<String>, name: &str) -> Option<String> {
    if let Some(s) = schema {
        return db.schemas.get(s)?.tables.contains_key(name).then(|| s.clone());
    }
    let mut hits = db.schemas.values().filter(|s| s.tables.contains_key(name));
    let first = hits.next()?;
    hits.next().is_none().then(|| first.name.clone())
}

fn tables_mut(db: &mut Database) -> impl Iterator<Item = &mut Table> {
    db.schemas.values_mut().flat_map(|s| s.tables.values_mut())
}

fn rename_table(db: &mut Database, schema: &str, old: &str, new: &str) {
    let old_name = QualifiedName::new(schema, old);
    let new_name = QualifiedName::new(schema, new);
    let s = db.schemas.get_mut(schema).expect("schema exists");
    let Some(mut t) = s.tables.remove(old) else { return };
    let (q_old, q_new) = (qualified(&old_name), qualified(&new_name));
    t.name = new_name.clone();
    for ix in t.indexes.values_mut() {
        ix.definition = ix
            .definition
            .replacen(&format!(" ON {q_old} "), &format!(" ON {q_new} "), 1)
            .replacen(&format!(" ON ONLY {q_old} "), &format!(" ON ONLY {q_new} "), 1);
    }
    s.tables.insert(new.to_string(), t);
    for t in tables_mut(db) {
        for k in t.constraints.values_mut() {
            if k.references.as_ref() == Some(&old_name) {
                k.references = Some(new_name.clone());
                k.definition = k.definition.replacen(
                    &format!("REFERENCES {q_old}("),
                    &format!("REFERENCES {q_new}("),
                    1,
                );
            }
        }
    }
}

fn rename_column(db: &mut Database, schema: &str, table: &str, old: &str, new: &str) {
    let tname = QualifiedName::new(schema, table);
    let (q_old, q_new) = (ident(old), ident(new));
    let Some(t) = db.schemas.get_mut(schema).and_then(|s| s.tables.get_mut(table)) else { return };
    let Some(col) = t.columns.iter_mut().find(|c| c.name == old) else { return };
    col.name = new.to_string();
    for c in &mut t.columns {
        c.default = c.default.as_deref().map(|d| replace_ident(d, &q_old, &q_new));
        c.generated = c.generated.as_deref().map(|g| replace_ident(g, &q_old, &q_new));
    }
    for k in t.constraints.values_mut() {
        k.definition = match k.kind {
            ConstraintKind::ForeignKey => {
                replace_in_group_after(&k.definition, "FOREIGN KEY", &q_old, &q_new)
            }
            _ => replace_ident(&k.definition, &q_old, &q_new),
        };
    }
    for ix in t.indexes.values_mut() {
        if let Some(u) = ix.definition.find(" USING ") {
            let (head, tail) = ix.definition.split_at(u);
            ix.definition = format!("{head}{}", replace_ident(tail, &q_old, &q_new));
        }
    }
    // Foreign keys elsewhere that reference the renamed column.
    let marker = format!("REFERENCES {}", qualified(&tname));
    for t in tables_mut(db) {
        for k in t.constraints.values_mut() {
            if k.references.as_ref() == Some(&tname) {
                k.definition = replace_in_group_after(&k.definition, &marker, &q_old, &q_new);
            }
        }
    }
}

fn rename_constraint(db: &mut Database, schema: &str, table: &str, old: &str, new: &str) {
    let Some(t) = db.schemas.get_mut(schema).and_then(|s| s.tables.get_mut(table)) else { return };
    if let Some(mut k) = t.constraints.remove(old) {
        k.name = new.to_string();
        t.constraints.insert(new.to_string(), k);
    }
}

fn rename_index(db: &mut Database, schema: Option<&str>, old: &str, new: &str) {
    let owners: Vec<(String, String)> = db
        .schemas
        .values()
        .filter(|s| schema.is_none_or(|x| x == s.name))
        .flat_map(|s| s.tables.values())
        .filter(|t| {
            t.indexes.contains_key(old)
                || t.constraints
                    .get(old)
                    .is_some_and(|k| k.kind != ConstraintKind::ForeignKey && k.kind != ConstraintKind::Check)
        })
        .map(|t| (t.name.schema.clone(), t.name.name.clone()))
        .collect();
    let [(s, tname)] = owners.as_slice() else { return };
    let t = db.schemas.get_mut(s).unwrap().tables.get_mut(tname).unwrap();
    if let Some(mut ix) = t.indexes.remove(old) {
        let (q_old, q_new) = (ident(old), ident(new));
        ix.definition =
            ix.definition.replacen(&format!("INDEX {q_old} ON "), &format!("INDEX {q_new} ON "), 1);
        ix.name = new.to_string();
        t.indexes.insert(new.to_string(), ix);
    } else {
        // Renaming a constraint's index renames the constraint.
        rename_constraint(db, &s.clone(), &tname.clone(), old, new);
    }
}

/// Applies the renames found in `sql`, in order, to `db`.
pub fn apply_renames(sql: &str, db: &mut Database) {
    for r in find_renames(sql) {
        match r {
            Rename::Table { schema, old, new } => {
                if let Some(s) = table_schema(db, &schema, &old) {
                    rename_table(db, &s, &old, &new);
                }
            }
            Rename::Column { schema, table, old, new } => {
                if let Some(s) = table_schema(db, &schema, &table) {
                    rename_column(db, &s, &table, &old, &new);
                }
            }
            Rename::Constraint { schema, table, old, new } => {
                if let Some(s) = table_schema(db, &schema, &table) {
                    rename_constraint(db, &s, &table, &old, &new);
                }
            }
            Rename::Index { schema, old, new } => rename_index(db, schema.as_deref(), &old, &new),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ecliptra_core::model::{Column, Constraint, Index, Schema};

    #[test]
    fn finds_renames() {
        let sql = r#"
            -- ALTER TABLE ignored RENAME TO nope;
            ALTER TABLE customers RENAME TO clients;
            alter table if exists only public."Orders" rename column "Total" to amount;
            ALTER TABLE users RENAME email TO email_address;
            ALTER TABLE users RENAME CONSTRAINT users_email_key TO users_email_address_key;
            ALTER INDEX IF EXISTS app.orders_idx RENAME TO orders_user_idx;
            /* ALTER INDEX x RENAME TO y; */
            UPDATE t SET note = 'ALTER TABLE a RENAME TO b';
            DO $$ BEGIN EXECUTE 'ALTER TABLE c RENAME TO d'; END $$;
            ALTER TABLE users ADD COLUMN x int, RENAME TO broken;
            ALTER TABLE users ALTER COLUMN name TYPE text
        "#;
        assert_eq!(
            find_renames(sql),
            vec![
                Rename::Table { schema: None, old: "customers".into(), new: "clients".into() },
                Rename::Column {
                    schema: Some("public".into()),
                    table: "Orders".into(),
                    old: "Total".into(),
                    new: "amount".into()
                },
                Rename::Column {
                    schema: None,
                    table: "users".into(),
                    old: "email".into(),
                    new: "email_address".into()
                },
                Rename::Constraint {
                    schema: None,
                    table: "users".into(),
                    old: "users_email_key".into(),
                    new: "users_email_address_key".into()
                },
                Rename::Index {
                    schema: Some("app".into()),
                    old: "orders_idx".into(),
                    new: "orders_user_idx".into()
                },
            ]
        );
    }

    fn qn(t: &str) -> QualifiedName {
        QualifiedName::new("public", t)
    }

    fn model() -> Database {
        let mut users = Table::new(qn("users"));
        users.columns.push(Column::new("id", "bigint"));
        users.columns.push(Column::new("email", "text"));
        users.constraints.insert(
            "users_pkey".into(),
            Constraint {
                name: "users_pkey".into(),
                kind: ConstraintKind::PrimaryKey,
                definition: "PRIMARY KEY (id)".into(),
                references: None,
            },
        );
        users.constraints.insert(
            "users_email_check".into(),
            Constraint {
                name: "users_email_check".into(),
                kind: ConstraintKind::Check,
                definition: "CHECK ((email <> ''::text))".into(),
                references: None,
            },
        );
        users.indexes.insert(
            "users_email_idx".into(),
            Index {
                name: "users_email_idx".into(),
                definition: "CREATE INDEX users_email_idx ON public.users USING btree (lower(email))".into(),
            },
        );
        let mut orders = Table::new(qn("orders"));
        orders.columns.push(Column::new("id", "bigint"));
        orders.columns.push(Column::new("user_id", "bigint"));
        orders.constraints.insert(
            "orders_user_id_fkey".into(),
            Constraint {
                name: "orders_user_id_fkey".into(),
                kind: ConstraintKind::ForeignKey,
                definition: "FOREIGN KEY (user_id) REFERENCES public.users(id)".into(),
                references: Some(qn("users")),
            },
        );
        let mut s = Schema::new("public");
        s.tables.insert("users".into(), users);
        s.tables.insert("orders".into(), orders);
        let mut db = Database::default();
        db.schemas.insert("public".into(), s);
        db
    }

    #[test]
    fn table_rename_rewrites_indexes_and_foreign_keys() {
        let mut db = model();
        apply_renames("ALTER TABLE users RENAME TO \"user\";", &mut db);
        let t = db.table(&qn("user")).expect("renamed");
        assert!(db.table(&qn("users")).is_none());
        assert_eq!(t.name, qn("user"));
        assert_eq!(
            t.indexes["users_email_idx"].definition,
            "CREATE INDEX users_email_idx ON public.\"user\" USING btree (lower(email))"
        );
        let fk = &db.table(&qn("orders")).unwrap().constraints["orders_user_id_fkey"];
        assert_eq!(fk.definition, "FOREIGN KEY (user_id) REFERENCES public.\"user\"(id)");
        assert_eq!(fk.references, Some(qn("user")));
    }

    #[test]
    fn column_rename_rewrites_expressions_but_not_other_tables_columns() {
        let mut db = model();
        apply_renames(
            "ALTER TABLE public.users RENAME COLUMN email TO mail; ALTER TABLE users RENAME id TO user_id;",
            &mut db,
        );
        let users = db.table(&qn("users")).unwrap();
        assert_eq!(users.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["user_id", "mail"]);
        assert_eq!(users.constraints["users_email_check"].definition, "CHECK ((mail <> ''::text))");
        assert_eq!(users.constraints["users_pkey"].definition, "PRIMARY KEY (user_id)");
        assert_eq!(
            users.indexes["users_email_idx"].definition,
            "CREATE INDEX users_email_idx ON public.users USING btree (lower(mail))"
        );
        // orders.user_id is a different column; only the referenced column changes.
        let fk = &db.table(&qn("orders")).unwrap().constraints["orders_user_id_fkey"];
        assert_eq!(fk.definition, "FOREIGN KEY (user_id) REFERENCES public.users(user_id)");
    }

    #[test]
    fn index_and_constraint_renames() {
        let mut db = model();
        apply_renames(
            "ALTER INDEX users_email_idx RENAME TO users_mail_idx;
             ALTER INDEX users_pkey RENAME TO users_pk;
             ALTER TABLE orders RENAME CONSTRAINT orders_user_id_fkey TO orders_user_fk;
             ALTER TABLE missing RENAME TO whatever;",
            &mut db,
        );
        let users = db.table(&qn("users")).unwrap();
        assert_eq!(
            users.indexes["users_mail_idx"].definition,
            "CREATE INDEX users_mail_idx ON public.users USING btree (lower(email))"
        );
        assert!(users.constraints.contains_key("users_pk") && !users.constraints.contains_key("users_pkey"));
        assert!(db.table(&qn("orders")).unwrap().constraints.contains_key("orders_user_fk"));
    }

    #[test]
    fn replace_ident_respects_boundaries_and_strings() {
        assert_eq!(replace_ident("(a + ab) || 'a'", "a", "x"), "(x + ab) || 'a'");
        assert_eq!(replace_ident("\"A\" + a", "\"A\"", "b"), "b + a");
    }
}
