//! Reads the catalog into the engine-agnostic model.
//!
//! Must run inside a transaction: `search_path` is set to `''` (transaction-local) so that
//! every name returned by `format_type`, `pg_get_expr`, `pg_get_constraintdef` and
//! `pg_get_indexdef` is fully schema-qualified, which makes the output independent of
//! session settings and directly usable when rendering SQL.

use crate::connect::driver_err;
use ecliptra_core::model::*;
use ecliptra_core::Result;
use tokio_postgres::GenericClient;

/// Excludes objects that belong to an extension.
const NOT_EXTENSION_MEMBER: &str =
    "NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.objid = {oid} AND d.deptype = 'e')";

fn not_ext(oid: &str) -> String {
    NOT_EXTENSION_MEMBER.replace("{oid}", oid)
}

pub async fn introspect<C: GenericClient>(tx: &C, schemas: &[String]) -> Result<Database> {
    tx.batch_execute("SELECT set_config('search_path', '', true)").await.map_err(driver_err)?;

    let mut db = Database::default();

    for row in tx
        .query("SELECT nspname FROM pg_namespace WHERE nspname = ANY($1)", &[&schemas])
        .await
        .map_err(driver_err)?
    {
        let name: String = row.get(0);
        db.schemas.insert(name.clone(), Schema::new(name));
    }

    // Enums.
    let sql = format!(
        "SELECT n.nspname, t.typname,
                COALESCE(array_agg(e.enumlabel::text ORDER BY e.enumsortorder) FILTER (WHERE e.enumlabel IS NOT NULL), '{{}}')
         FROM pg_type t
         JOIN pg_namespace n ON n.oid = t.typnamespace
         LEFT JOIN pg_enum e ON e.enumtypid = t.oid
         WHERE t.typtype = 'e' AND n.nspname = ANY($1) AND {}
         GROUP BY 1, 2",
        not_ext("t.oid")
    );
    for row in tx.query(&sql, &[&schemas]).await.map_err(driver_err)? {
        let (schema, name): (String, String) = (row.get(0), row.get(1));
        let e = EnumType { name: QualifiedName::new(&schema, &name), values: row.get(2) };
        if let Some(s) = db.schemas.get_mut(&schema) {
            s.enums.insert(name, e);
        }
    }

    // Tables: plain, non-partition tables only.
    let table_filter =
        format!("c.relkind = 'r' AND NOT c.relispartition AND n.nspname = ANY($1) AND {}", not_ext("c.oid"));
    let sql = format!(
        "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE {table_filter}"
    );
    for row in tx.query(&sql, &[&schemas]).await.map_err(driver_err)? {
        let (schema, name): (String, String) = (row.get(0), row.get(1));
        if let Some(s) = db.schemas.get_mut(&schema) {
            s.tables.insert(name.clone(), Table::new(QualifiedName::new(schema, name)));
        }
    }

    // Columns.
    let sql = format!(
        "SELECT n.nspname, c.relname, a.attname,
                format_type(a.atttypid, a.atttypmod),
                a.attnotnull,
                pg_get_expr(ad.adbin, ad.adrelid),
                a.attidentity::text,
                a.attgenerated::text,
                a.attidentity = '' AND a.attgenerated = '' AND ad.adbin IS NOT NULL AND EXISTS (
                    SELECT 1 FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S'
                    WHERE d.refobjid = c.oid AND d.refobjsubid = a.attnum AND d.deptype = 'a'
                ) AS serial
         FROM pg_attribute a
         JOIN pg_class c ON c.oid = a.attrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
         WHERE a.attnum > 0 AND NOT a.attisdropped AND {table_filter}
         ORDER BY n.nspname, c.relname, a.attnum"
    );
    for row in tx.query(&sql, &[&schemas]).await.map_err(driver_err)? {
        let Some(table) = table_mut(&mut db, row.get(0), row.get(1)) else {
            continue;
        };
        let expr: Option<String> = row.get(5);
        let identity: String = row.get(6);
        let generated: String = row.get(7);
        let serial: bool = row.get(8);
        let mut col = Column::new(row.get::<_, String>(2), row.get::<_, String>(3));
        col.nullable = !row.get::<_, bool>(4);
        col.identity = match identity.as_str() {
            "a" => Some(Identity::Always),
            "d" => Some(Identity::ByDefault),
            _ => None,
        };
        col.serial = serial;
        match generated.as_str() {
            "s" => col.generated = expr.map(|e| format!("({e}) STORED")),
            "v" => col.generated = expr.map(|e| format!("({e}) VIRTUAL")),
            // A serial default references a sequence whose name is an implementation detail.
            _ if !serial => col.default = expr,
            _ => {}
        }
        table.columns.push(col);
    }

    // Constraints (NOT NULL constraints of PG18+ are represented on the column).
    let sql = format!(
        "SELECT n.nspname, c.relname, con.conname, con.contype::text,
                pg_get_constraintdef(con.oid), fn.nspname, fc.relname
         FROM pg_constraint con
         JOIN pg_class c ON c.oid = con.conrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         LEFT JOIN pg_class fc ON fc.oid = con.confrelid
         LEFT JOIN pg_namespace fn ON fn.oid = fc.relnamespace
         WHERE con.contype IN ('p', 'u', 'c', 'x', 'f') AND con.conislocal AND con.conparentid = 0
           AND {table_filter}"
    );
    for row in tx.query(&sql, &[&schemas]).await.map_err(driver_err)? {
        let Some(table) = table_mut(&mut db, row.get(0), row.get(1)) else {
            continue;
        };
        let kind = match row.get::<_, String>(3).as_str() {
            "p" => ConstraintKind::PrimaryKey,
            "u" => ConstraintKind::Unique,
            "c" => ConstraintKind::Check,
            "x" => ConstraintKind::Exclusion,
            _ => ConstraintKind::ForeignKey,
        };
        let ref_schema: Option<String> = row.get(5);
        let ref_table: Option<String> = row.get(6);
        let name: String = row.get(2);
        table.constraints.insert(
            name.clone(),
            Constraint {
                name,
                kind,
                definition: row.get(4),
                references: ref_schema.zip(ref_table).map(|(s, t)| QualifiedName::new(s, t)),
            },
        );
    }

    // Indexes not backing a constraint.
    let sql = format!(
        "SELECT n.nspname, c.relname, i.relname, pg_get_indexdef(ix.indexrelid), ix.indisvalid
         FROM pg_index ix
         JOIN pg_class i ON i.oid = ix.indexrelid
         JOIN pg_class c ON c.oid = ix.indrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE {table_filter}
           AND NOT EXISTS (SELECT 1 FROM pg_constraint con
                           WHERE con.conindid = ix.indexrelid AND con.conrelid = ix.indrelid
                             AND con.contype IN ('p', 'u', 'x'))"
    );
    for row in tx.query(&sql, &[&schemas]).await.map_err(driver_err)? {
        let Some(table) = table_mut(&mut db, row.get(0), row.get(1)) else {
            continue;
        };
        let name: String = row.get(2);
        let mut index = Index::new(name.clone(), row.get::<_, String>(3));
        // A failed or still running CREATE INDEX CONCURRENTLY leaves an invalid index behind.
        index.valid = row.get(4);
        table.indexes.insert(name, index);
    }

    // Everything else living in the managed schemas is reported, not managed.
    let sql = format!(
        "SELECT kind || ' ' || name FROM (
            SELECT CASE
                     WHEN c.relkind = 'v' THEN 'view'
                     WHEN c.relkind = 'm' THEN 'materialized view'
                     WHEN c.relkind = 'p' THEN 'partitioned table'
                     WHEN c.relkind = 'f' THEN 'foreign table'
                     WHEN c.relkind = 'S' THEN 'sequence'
                     ELSE 'partition'
                   END AS kind,
                   n.nspname || '.' || c.relname AS name
            FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE n.nspname = ANY($1) AND {ext}
              AND (c.relkind IN ('v', 'm', 'p', 'f') OR (c.relkind = 'r' AND c.relispartition)
                   OR (c.relkind = 'S' AND NOT EXISTS (
                         SELECT 1 FROM pg_depend d WHERE d.objid = c.oid AND d.deptype IN ('a', 'i'))))
            UNION ALL
            SELECT CASE p.prokind WHEN 'p' THEN 'procedure' WHEN 'a' THEN 'aggregate' ELSE 'function' END,
                   n.nspname || '.' || p.proname
            FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace
            WHERE n.nspname = ANY($1) AND {pext}
            UNION ALL
            SELECT 'trigger', n.nspname || '.' || c.relname || '.' || t.tgname
            FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE NOT t.tgisinternal AND n.nspname = ANY($1)
         ) o ORDER BY 1",
        ext = not_ext("c.oid"),
        pext = not_ext("p.oid"),
    );
    for row in tx.query(&sql, &[&schemas]).await.map_err(driver_err)? {
        db.unmanaged.push(row.get(0));
    }

    Ok(db)
}

fn table_mut(db: &mut Database, schema: String, table: String) -> Option<&mut Table> {
    db.schemas.get_mut(&schema)?.tables.get_mut(&table)
}
