use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use sqlx::{AssertSqlSafe, Row};

use crate::db::{DbPool, Engine};
use crate::error::AppError;
use crate::meta_commands::{parse_table_ref, pg_relation_oid_sql, quote_identifier, TableRef};

/// Table / view info (for tree nodes in the schema browser).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TableInfo {
    /// Table name (without schema qualification)
    pub name: String,
    /// Owning schema name (PostgreSQL only; None for MySQL / SQLite)
    pub schema: Option<String>,
    /// "table" or "view"
    pub kind: String,
    /// Qualified name that can be embedded in SQL. The frontend uses this value as-is for the
    /// `table` argument of list_columns and for insertion into the editor
    pub qualified_name: String,
}

/// Column info.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ColumnInfo {
    pub name: String,
    /// Column type (as written in the engine's catalog)
    pub data_type: String,
    /// Whether the column is nullable
    pub nullable: bool,
}

/// Builds a qualified name that can be embedded in SQL. PostgreSQL's public schema is not
/// qualified because it resolves via the default search_path.
fn build_qualified_name(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) if s != "public" => format!("{s}.{name}"),
        _ => name.to_string(),
    }
}

/// The name the TABLES pane shows and passes back to list_columns (`TableInfo.qualified_name`).
/// Unlike build_qualified_name (the completion map keys, read by the frontend's SQL completion),
/// a part that is not a plain identifier is quoted the way the engine writes it — `"User"` on
/// PostgreSQL (which folds unquoted names), `"Order Details"`, `` `order-items` `` on MySQL —
/// so the name means the same table when it comes back (parse_table_ref) and when it is pasted
/// into SQL. PostgreSQL's public schema is left out, as in build_qualified_name.
pub(crate) fn table_info_name(engine: Engine, schema: Option<&str>, name: &str) -> String {
    let quote = if engine == Engine::MySql { '`' } else { '"' };
    let part = |part: &str| {
        let mut chars = part.chars();
        let plain = match chars.next() {
            Some(c) if engine == Engine::Postgres => {
                (c.is_ascii_lowercase() || c == '_')
                    && chars.all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '$'
                    })
            }
            Some(c) => {
                (c.is_ascii_alphabetic() || c == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
            }
            None => false,
        };
        if plain {
            part.to_string()
        } else {
            quote_identifier(part, quote)
        }
    };
    match schema {
        Some(s) if !(engine == Engine::Postgres && s == "public") => {
            format!("{}.{}", part(s), part(name))
        }
        _ => part(name),
    }
}

/// PostgreSQL: the oid lookup of pg_relation_oid_sql with the names bound ($1 = table,
/// $2 = schema), and the values to bind in that order.
fn pg_bound_relation(table: &TableRef) -> (String, Vec<String>) {
    let mut binds = vec![table.table.pg_name()];
    let schema = table.schema.as_ref().map(|s| {
        binds.push(s.pg_name());
        "$2::text"
    });
    (pg_relation_oid_sql("$1::text", schema), binds)
}

/// SQLite: a pragma table-valued function on the table with the names bound (`?1` = table,
/// `?2` = schema; the schema is the function's own argument), and the values to bind.
fn sqlite_bound_pragma(function: &str, table: &TableRef) -> (String, Vec<String>) {
    match &table.schema {
        Some(schema) => (
            format!("{function}(?1, ?2)"),
            vec![table.table.text.clone(), schema.text.clone()],
        ),
        None => (format!("{function}(?1)"), vec![table.table.text.clone()]),
    }
}

/// Returns the list of tables / views on the connection.
/// The catalog queries are equivalent to \dt / \dv in meta_commands.
pub async fn fetch_tables(pool: &DbPool) -> Result<Vec<TableInfo>, AppError> {
    match pool {
        DbPool::Postgres(p) => {
            let rows = sqlx::query(
                "SELECT n.nspname AS schema, c.relname AS name, \
                 CASE WHEN c.relkind IN ('v','m') THEN 'view' ELSE 'table' END AS kind \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r','p','v','m') \
                   AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
                 ORDER BY 1, 2",
            )
            .fetch_all(p)
            .await?;
            Ok(rows
                .iter()
                .map(|row| {
                    let schema: String = row.try_get(0).unwrap_or_default();
                    let name: String = row.try_get(1).unwrap_or_default();
                    let kind: String = row.try_get(2).unwrap_or_else(|_| "table".into());
                    TableInfo {
                        qualified_name: table_info_name(Engine::Postgres, Some(&schema), &name),
                        name,
                        schema: Some(schema),
                        kind,
                    }
                })
                .collect())
        }
        DbPool::MySql(p) => {
            // Empty when DATABASE() is NULL (no target database specified)
            let rows = sqlx::query(
                "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = DATABASE() ORDER BY TABLE_NAME",
            )
            .fetch_all(p)
            .await?;
            Ok(rows
                .iter()
                .map(|row| {
                    let name: String = row.try_get(0).unwrap_or_default();
                    let table_type: String = row.try_get(1).unwrap_or_default();
                    let kind = if table_type.eq_ignore_ascii_case("VIEW") {
                        "view"
                    } else {
                        "table"
                    };
                    TableInfo {
                        qualified_name: table_info_name(Engine::MySql, None, &name),
                        name,
                        schema: None,
                        kind: kind.to_string(),
                    }
                })
                .collect())
        }
        DbPool::Sqlite(p) => {
            let rows = sqlx::query(
                "SELECT name, type FROM sqlite_master \
                 WHERE type IN ('table', 'view') \
                   AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
                 ORDER BY type, name",
            )
            .fetch_all(p)
            .await?;
            Ok(rows
                .iter()
                .map(|row| {
                    let name: String = row.try_get(0).unwrap_or_default();
                    let kind: String = row.try_get(1).unwrap_or_else(|_| "table".into());
                    TableInfo {
                        qualified_name: table_info_name(Engine::Sqlite, None, &name),
                        name,
                        schema: None,
                        kind,
                    }
                })
                .collect())
        }
        // Engines without a table concept (the frontend does not call this when
        // capabilities.supports_tables = false, but return empty so a direct call does not break)
        DbPool::Redis(_) => Ok(vec![]),
        // Elasticsearch returns the index list as "tables"
        DbPool::Elasticsearch(client) => {
            crate::engines::elasticsearch::fetch_indices(client).await
        }
        DbPool::DuckDb(handle) => crate::engines::duckdb::fetch_tables(handle).await,
        // DynamoDB returns the table list (ListTables)
        DbPool::DynamoDb(client) => crate::engines::dynamodb::fetch_tables(client).await,
        DbPool::MsSql(handle) => crate::engines::mssql::fetch_tables(handle).await,
    }
}

/// Returns the list of columns of a table. `table` is read by parse_table_ref (the TABLES pane
/// passes its qualified_name) and the names are bound into the catalog queries, never
/// embedded, so any table name works.
pub async fn fetch_columns(pool: &DbPool, table: &str) -> Result<Vec<ColumnInfo>, AppError> {
    // Elasticsearch index names (hyphens, dots, etc.) are not SQL names (parse_table_ref would
    // split them at the dots), so use the module's own validation
    // (a character set safe as a URL path) and return the mapping fields
    if let DbPool::Elasticsearch(client) = pool {
        return crate::engines::elasticsearch::fetch_index_columns(client, table).await;
    }
    // DynamoDB table names (dots and hyphens allowed) also do not fit the SQL identifier rules,
    // so DescribeTable with the module's own validation (DynamoDB naming rules)
    if let DbPool::DynamoDb(client) = pool {
        return crate::engines::dynamodb::fetch_columns(client, table).await;
    }
    // SQL Server table names come bracketed (`[dbo].[Order Details]`); the module reads them
    // and queries INFORMATION_SCHEMA with @P1 / @P2 bindings
    if let DbPool::MsSql(handle) = pool {
        return crate::engines::mssql::fetch_columns(handle, table).await;
    }
    // DuckDB queries information_schema with the table name bound
    if let DbPool::DuckDb(handle) = pool {
        return crate::engines::duckdb::fetch_columns(handle, table).await;
    }
    let columns: Vec<ColumnInfo> = match pool {
        DbPool::Postgres(p) => {
            let r = parse_table_ref(Engine::Postgres, table)?;
            let (rel, binds) = pg_bound_relation(&r);
            let sql = format!(
                "SELECT a.attname AS name, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type, \
                 NOT a.attnotnull AS nullable \
                 FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid = {rel} \
                   AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum"
            );
            bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
                .fetch_all(p)
                .await?
                .iter()
                .map(|row| ColumnInfo {
                    name: row.try_get(0).unwrap_or_default(),
                    data_type: row.try_get(1).unwrap_or_default(),
                    nullable: row.try_get(2).unwrap_or(true),
                })
                .collect()
        }
        DbPool::MySql(p) => {
            // For the db.table form, also narrow by TABLE_SCHEMA
            let r = parse_table_ref(Engine::MySql, table)?;
            let (schema_part, table_part) = (r.schema.map(|s| s.text), r.table.text);
            sqlx::query(
                "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ? \
                 ORDER BY ORDINAL_POSITION",
            )
            .bind(schema_part)
            .bind(table_part)
            .fetch_all(p)
            .await?
            .iter()
            .map(|row| ColumnInfo {
                name: row.try_get(0).unwrap_or_default(),
                data_type: row.try_get(1).unwrap_or_default(),
                nullable: row
                    .try_get::<String, _>(2)
                    .map(|v| v.eq_ignore_ascii_case("YES"))
                    .unwrap_or(true),
            })
            .collect()
        }
        DbPool::Sqlite(p) => {
            let r = parse_table_ref(Engine::Sqlite, table)?;
            let (info, binds) = sqlite_bound_pragma("pragma_table_info", &r);
            let sql = format!("SELECT {SQLITE_TABLE_INFO_COLUMNS} FROM {info}");
            bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
                .fetch_all(p)
                .await?
                .iter()
                .map(|row| ColumnInfo {
                    // SQLITE_TABLE_INFO_COLUMNS: (cid, name, type, notnull, dflt_value, pk)
                    name: row.try_get(1).unwrap_or_default(),
                    data_type: row.try_get(2).unwrap_or_default(),
                    nullable: row.try_get::<i64, _>(3).map(|v| v == 0).unwrap_or(true),
                })
                .collect()
        }
        DbPool::Redis(_) => {
            return Err(AppError::Config(
                "This engine does not have tables".into(),
            ));
        }
        // Already handled by the early return at the top
        DbPool::Elasticsearch(_) | DbPool::DuckDb(_) | DbPool::DynamoDb(_) | DbPool::MsSql(_) => {
            unreachable!()
        }
    };
    // The catalogs return empty rather than an error for a nonexistent table,
    // so raise an explicit error here
    if columns.is_empty() {
        return Err(AppError::Config(format!("Table not found: {table}")));
    }
    Ok(columns)
}

/// Returns the column names that make up the table's primary key (PRIMARY KEY).
/// Used to build the WHERE clause of UPDATE for cell edits in the result grid.
/// Returns empty for tables without a primary key (the caller makes them non-editable).
/// The names are bound, as in fetch_columns. A table that does not exist has no keys.
pub async fn fetch_primary_keys(pool: &DbPool, table: &str) -> Result<Vec<String>, AppError> {
    // Elasticsearch has no concept of a primary key (cell editing is also unsupported)
    if matches!(pool, DbPool::Elasticsearch(_)) {
        return Ok(vec![]);
    }
    // DynamoDB key schema (PK / SK), validated by the module (DynamoDB naming rules)
    if let DbPool::DynamoDb(client) = pool {
        return crate::engines::dynamodb::fetch_primary_keys(client, table).await;
    }
    // SQL Server reads its bracketed names and binds them (same as fetch_columns)
    if let DbPool::MsSql(handle) = pool {
        return crate::engines::mssql::fetch_primary_keys(handle, table).await;
    }
    if let DbPool::DuckDb(handle) = pool {
        return crate::engines::duckdb::fetch_primary_keys(handle, table).await;
    }
    let keys: Vec<String> = match pool {
        DbPool::Postgres(p) => {
            // Look up the columns of the primary key index via pg_index.indisprimary.
            // The order of a composite primary key does not affect building the WHERE, so attnum order is fine.
            let r = parse_table_ref(Engine::Postgres, table)?;
            let (rel, binds) = pg_bound_relation(&r);
            let sql = format!(
                "SELECT a.attname \
                 FROM pg_catalog.pg_index i \
                 JOIN pg_catalog.pg_attribute a \
                   ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
                 WHERE i.indrelid = {rel} AND i.indisprimary \
                 ORDER BY a.attnum"
            );
            bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
                .fetch_all(p)
                .await?
                .iter()
                .map(|row| row.try_get::<String, _>(0).unwrap_or_default())
                .collect()
        }
        DbPool::MySql(p) => {
            // For the db.table form, also narrow by TABLE_SCHEMA
            let r = parse_table_ref(Engine::MySql, table)?;
            let (schema_part, table_part) = (r.schema.map(|s| s.text), r.table.text);
            sqlx::query(
                "SELECT COLUMN_NAME FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ? \
                   AND COLUMN_KEY = 'PRI' \
                 ORDER BY ORDINAL_POSITION",
            )
            .bind(schema_part)
            .bind(table_part)
            .fetch_all(p)
            .await?
            .iter()
            .map(|row| row.try_get::<String, _>(0).unwrap_or_default())
            .collect()
        }
        DbPool::Sqlite(p) => {
            // SQLITE_TABLE_INFO_COLUMNS: (cid, name, type, notnull, dflt_value, pk).
            // pk > 0 marks the primary key columns (the value is the 1-based order).
            let r = parse_table_ref(Engine::Sqlite, table)?;
            let (info, binds) = sqlite_bound_pragma("pragma_table_info", &r);
            let sql = format!("SELECT {SQLITE_TABLE_INFO_COLUMNS} FROM {info}");
            let mut rows: Vec<(i64, String)> =
                bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
                    .fetch_all(p)
                    .await?
                    .iter()
                    .filter_map(|row| {
                        let pk: i64 = row.try_get(5).unwrap_or(0);
                        if pk > 0 {
                            Some((pk, row.try_get::<String, _>(1).unwrap_or_default()))
                        } else {
                            None
                        }
                    })
                    .collect();
            rows.sort_by_key(|(pk, _)| *pk);
            rows.into_iter().map(|(_, name)| name).collect()
        }
        DbPool::Redis(_) => vec![],
        // Already handled by the early return at the top
        DbPool::Elasticsearch(_) | DbPool::DuckDb(_) | DbPool::DynamoDb(_) | DbPool::MsSql(_) => {
            unreachable!()
        }
    };
    Ok(keys)
}

/// A single-column foreign key of a table (for following a reference from a result cell,
/// CYBERNEURA-DEV-1319). Composite foreign keys are left out: one cell value cannot identify
/// the referenced row.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ForeignKeyInfo {
    /// Column of the table that holds the reference
    pub column: String,
    /// Schema (PostgreSQL) / database (MySQL) / attached database (SQLite) of the referenced
    /// table. Always given for PostgreSQL and MySQL so that the generated SELECT does not
    /// depend on the search_path / current database; None for the main SQLite database
    pub ref_schema: Option<String>,
    /// Referenced table (as stored in the catalog, not quoted)
    pub ref_table: String,
    /// Referenced column
    pub ref_column: String,
}

/// Returns the single-column foreign keys of a table (MySQL / PostgreSQL / SQLite; empty for
/// the other engines). A column that is the source of several single-column foreign keys keeps
/// the first one (by constraint name), so each column has at most one target.
/// The names are bound, as in fetch_columns.
pub async fn fetch_foreign_keys(
    pool: &DbPool,
    table: &str,
) -> Result<Vec<ForeignKeyInfo>, AppError> {
    if !matches!(
        pool,
        DbPool::Postgres(_) | DbPool::MySql(_) | DbPool::Sqlite(_)
    ) {
        return Ok(vec![]);
    }
    let mut keys: Vec<ForeignKeyInfo> = match pool {
        DbPool::Postgres(p) => {
            // conkey / confkey of a single-column foreign key have exactly one element
            let r = parse_table_ref(Engine::Postgres, table)?;
            let (rel, binds) = pg_bound_relation(&r);
            let sql = format!(
                "SELECT a.attname, rn.nspname, rc.relname, ra.attname \
                 FROM pg_catalog.pg_constraint con \
                 JOIN pg_catalog.pg_attribute a \
                   ON a.attrelid = con.conrelid AND a.attnum = con.conkey[1] \
                 JOIN pg_catalog.pg_class rc ON rc.oid = con.confrelid \
                 JOIN pg_catalog.pg_namespace rn ON rn.oid = rc.relnamespace \
                 JOIN pg_catalog.pg_attribute ra \
                   ON ra.attrelid = con.confrelid AND ra.attnum = con.confkey[1] \
                 WHERE con.conrelid = {rel} AND con.contype = 'f' \
                   AND cardinality(con.conkey) = 1 \
                 ORDER BY a.attnum, con.conname"
            );
            bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
                .fetch_all(p)
                .await?
                .iter()
                .map(|row| ForeignKeyInfo {
                    column: row.try_get(0).unwrap_or_default(),
                    ref_schema: row.try_get(1).ok(),
                    ref_table: row.try_get(2).unwrap_or_default(),
                    ref_column: row.try_get(3).unwrap_or_default(),
                })
                .collect()
        }
        DbPool::MySql(p) => {
            let r = parse_table_ref(Engine::MySql, table)?;
            let (schema_part, table_part) = (r.schema.map(|s| s.text), r.table.text);
            // A constraint with more than one KEY_COLUMN_USAGE row is a composite key
            sqlx::query(
                "SELECT k.COLUMN_NAME, k.REFERENCED_TABLE_SCHEMA, k.REFERENCED_TABLE_NAME, \
                   k.REFERENCED_COLUMN_NAME \
                 FROM information_schema.KEY_COLUMN_USAGE k \
                 WHERE k.TABLE_SCHEMA = COALESCE(?, DATABASE()) AND k.TABLE_NAME = ? \
                   AND k.REFERENCED_TABLE_NAME IS NOT NULL \
                   AND (SELECT COUNT(*) FROM information_schema.KEY_COLUMN_USAGE k2 \
                        WHERE k2.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA \
                          AND k2.TABLE_NAME = k.TABLE_NAME \
                          AND k2.CONSTRAINT_NAME = k.CONSTRAINT_NAME) = 1 \
                 ORDER BY k.CONSTRAINT_NAME",
            )
            .bind(schema_part)
            .bind(table_part)
            .fetch_all(p)
            .await?
            .iter()
            .map(|row| ForeignKeyInfo {
                column: row.try_get(0).unwrap_or_default(),
                ref_schema: row.try_get(1).ok(),
                ref_table: row.try_get(2).unwrap_or_default(),
                ref_column: row.try_get(3).unwrap_or_default(),
            })
            .collect()
        }
        DbPool::Sqlite(p) => {
            fetch_sqlite_foreign_keys(p, &parse_table_ref(Engine::Sqlite, table)?).await?
        }
        _ => unreachable!(),
    };
    // One target per column (the first by the ORDER BY above)
    let mut seen = std::collections::HashSet::new();
    keys.retain(|k| {
        !k.column.is_empty() && !k.ref_table.is_empty() && seen.insert(k.column.clone())
    });
    Ok(keys)
}

/// SQLite: `pragma_foreign_key_list` returns one row per column of each foreign key (`id`
/// groups them). `to` is NULL when the key references the parent's primary key implicitly
/// (`REFERENCES parent`), so resolve it from the parent's single-column primary key.
async fn fetch_sqlite_foreign_keys(
    p: &sqlx::SqlitePool,
    table: &TableRef,
) -> Result<Vec<ForeignKeyInfo>, AppError> {
    let schema = table.schema.as_ref().map(|s| s.text.as_str());
    let (list, binds) = sqlite_bound_pragma("pragma_foreign_key_list", table);
    let sql = format!(
        "SELECT f.\"from\", f.\"table\", f.\"to\" FROM {list} f \
         WHERE f.id IN (SELECT id FROM {list} GROUP BY id HAVING COUNT(*) = 1) \
         ORDER BY f.id"
    );
    let rows: Vec<(String, String, Option<String>)> =
        bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
            .fetch_all(p)
            .await?
            .iter()
            .map(|row| {
                (
                    row.try_get(0).unwrap_or_default(),
                    row.try_get(1).unwrap_or_default(),
                    row.try_get::<Option<String>, _>(2).ok().flatten(),
                )
            })
            .collect();
    let mut keys = Vec::new();
    for (column, ref_table, to) in rows {
        let ref_column = match to {
            Some(to) if !to.is_empty() => to,
            _ => {
                // The implicit target is the parent's primary key; only a single-column one
                // fits. The parent lives in the same database as the child
                let parent = TableRef {
                    schema: table.schema.clone(),
                    table: crate::meta_commands::NamePart {
                        text: ref_table.clone(),
                        quoted: true,
                    },
                };
                let (info, binds) = sqlite_bound_pragma("pragma_table_info", &parent);
                let sql = format!("SELECT name FROM {info} WHERE pk > 0 ORDER BY pk");
                let pk: Vec<String> = bind_all(sqlx::query(AssertSqlSafe(sql.as_str())), binds)
                    .fetch_all(p)
                    .await?
                    .iter()
                    .map(|row| row.try_get::<String, _>(0).unwrap_or_default())
                    .collect();
                match pk.as_slice() {
                    [only] => only.clone(),
                    _ => continue,
                }
            }
        };
        keys.push(ForeignKeyInfo {
            column,
            ref_schema: schema.map(str::to_string),
            ref_table,
            ref_column,
        });
    }
    Ok(keys)
}

/// The columns pragma_table_info returns, in the order of `PRAGMA table_info`.
const SQLITE_TABLE_INFO_COLUMNS: &str = "cid, name, type, \"notnull\", dflt_value, pk";

/// Binds `values` in order (the names of a table reference).
fn bind_all<'q, DB: sqlx::Database>(
    mut query: sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>,
    values: Vec<String>,
) -> sqlx::query::Query<'q, DB, <DB as sqlx::Database>::Arguments>
where
    String: sqlx::Encode<'q, DB> + sqlx::Type<DB>,
{
    for value in values {
        query = query.bind(value);
    }
    query
}

/// Fetches all columns of all tables at once and returns a map of qualified table name ->
/// column list. Used to fill the cache for get_schema_map (SQL completion).
pub async fn fetch_all_columns(
    pool: &DbPool,
) -> Result<BTreeMap<String, Vec<ColumnInfo>>, AppError> {
    let mut map: BTreeMap<String, Vec<ColumnInfo>> = BTreeMap::new();
    match pool {
        DbPool::Postgres(p) => {
            let rows = sqlx::query(
                "SELECT n.nspname, c.relname, a.attname, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod), \
                 NOT a.attnotnull \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE c.relkind IN ('r','p','v','m') \
                   AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
                   AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY n.nspname, c.relname, a.attnum",
            )
            .fetch_all(p)
            .await?;
            for row in &rows {
                let schema: String = row.try_get(0).unwrap_or_default();
                let name: String = row.try_get(1).unwrap_or_default();
                let key = build_qualified_name(Some(&schema), &name);
                map.entry(key).or_default().push(ColumnInfo {
                    name: row.try_get(2).unwrap_or_default(),
                    data_type: row.try_get(3).unwrap_or_default(),
                    nullable: row.try_get(4).unwrap_or(true),
                });
            }
        }
        DbPool::MySql(p) => {
            let rows = sqlx::query(
                "SELECT TABLE_NAME, COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE \
                 FROM information_schema.COLUMNS \
                 WHERE TABLE_SCHEMA = DATABASE() \
                 ORDER BY TABLE_NAME, ORDINAL_POSITION",
            )
            .fetch_all(p)
            .await?;
            for row in &rows {
                let table: String = row.try_get(0).unwrap_or_default();
                map.entry(table).or_default().push(ColumnInfo {
                    name: row.try_get(1).unwrap_or_default(),
                    data_type: row.try_get(2).unwrap_or_default(),
                    nullable: row
                        .try_get::<String, _>(3)
                        .map(|v| v.eq_ignore_ascii_case("YES"))
                        .unwrap_or(true),
                });
            }
        }
        DbPool::Sqlite(p) => {
            // Join pragma_table_info as a table-valued function to fetch everything in one query
            let rows = sqlx::query(
                "SELECT m.name, p.name, p.type, p.\"notnull\" \
                 FROM sqlite_master m, pragma_table_info(m.name) p \
                 WHERE m.type IN ('table', 'view') \
                   AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
                 ORDER BY m.name, p.cid",
            )
            .fetch_all(p)
            .await?;
            for row in &rows {
                let table: String = row.try_get(0).unwrap_or_default();
                map.entry(table).or_default().push(ColumnInfo {
                    name: row.try_get(1).unwrap_or_default(),
                    data_type: row.try_get(2).unwrap_or_default(),
                    nullable: row.try_get::<i64, _>(3).map(|v| v == 0).unwrap_or(true),
                });
            }
        }
        // Engines without a table / column concept, and engines that do not use SQL completion
        // (Elasticsearch / DynamoDB; DynamoDB is schemaless, so the full set of columns
        // cannot be determined) are returned empty
        DbPool::Redis(_) | DbPool::Elasticsearch(_) | DbPool::DynamoDb(_) => {}
        DbPool::MsSql(handle) => {
            return crate::engines::mssql::fetch_all_columns(handle).await;
        }
        DbPool::DuckDb(handle) => {
            return crate::engines::duckdb::fetch_all_columns(handle).await;
        }
    }
    Ok(map)
}

/// Cache of schema info. The key is (connection name, active schema name).
/// Shared by the schema browser (list_tables / list_columns) and SQL completion
/// (get_schema_map).
/// Cleared entirely by reset_connections, and per connection by set_active_schema.
#[derive(Default)]
pub struct SchemaCache {
    inner: tokio::sync::Mutex<HashMap<(String, String), CachedSchema>>,
    /// Advanced by every invalidation. A catalog read that started before an invalidation must
    /// not store its (possibly older) result afterwards: see put_all_columns_if_current.
    epoch: std::sync::atomic::AtomicU64,
}

/// Cache contents for one (connection, schema).
#[derive(Default)]
struct CachedSchema {
    /// Table list (None if not yet fetched)
    tables: Option<Vec<TableInfo>>,
    /// Qualified table name -> column list for SQL completion (fetch_all_columns; the keys are
    /// the bare catalog spelling, build_qualified_name)
    columns: HashMap<String, Vec<ColumnInfo>>,
    /// Table name as given to list_columns -> column list (lazy loading on tree expansion).
    /// Kept apart from `columns`: the TABLES pane passes quoted names (`"public"."User"`),
    /// which must not show up as extra tables in the completion map
    looked_up: HashMap<String, Vec<ColumnInfo>>,
    /// Whether columns covers all tables (whether fetch_all_columns has been done)
    columns_complete: bool,
}

impl SchemaCache {
    fn key(connection: &str, schema: &str) -> (String, String) {
        (connection.to_string(), schema.to_string())
    }

    pub async fn get_tables(&self, connection: &str, schema: &str) -> Option<Vec<TableInfo>> {
        self.inner
            .lock()
            .await
            .get(&Self::key(connection, schema))?
            .tables
            .clone()
    }

    pub async fn put_tables(&self, connection: &str, schema: &str, tables: &[TableInfo]) {
        let mut inner = self.inner.lock().await;
        inner
            .entry(Self::key(connection, schema))
            .or_default()
            .tables = Some(tables.to_vec());
    }

    pub async fn get_columns(
        &self,
        connection: &str,
        schema: &str,
        table: &str,
    ) -> Option<Vec<ColumnInfo>> {
        self.inner
            .lock()
            .await
            .get(&Self::key(connection, schema))?
            .looked_up
            .get(table)
            .cloned()
    }

    pub async fn put_columns(
        &self,
        connection: &str,
        schema: &str,
        table: &str,
        columns: &[ColumnInfo],
    ) {
        let mut inner = self.inner.lock().await;
        inner
            .entry(Self::key(connection, schema))
            .or_default()
            .looked_up
            .insert(table.to_string(), columns.to_vec());
    }

    /// Registers the columns of all tables at once (tests; the app goes through
    /// put_all_columns_if_current).
    #[cfg(test)]
    pub async fn put_all_columns(
        &self,
        connection: &str,
        schema: &str,
        columns: BTreeMap<String, Vec<ColumnInfo>>,
    ) {
        let mut inner = self.inner.lock().await;
        let entry = inner.entry(Self::key(connection, schema)).or_default();
        entry.columns = columns.into_iter().collect();
        entry.columns_complete = true;
    }

    /// The invalidation epoch to remember before a catalog read (see put_all_columns_if_current)
    pub fn epoch(&self) -> u64 {
        self.epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// put_all_columns, unless the cache was invalidated since `epoch` was read: the catalog
    /// read may predate the change that caused the invalidation (a DDL followed by a refresh),
    /// and storing it would bring the stale tables back.
    pub async fn put_all_columns_if_current(
        &self,
        connection: &str,
        schema: &str,
        columns: BTreeMap<String, Vec<ColumnInfo>>,
        epoch: u64,
    ) {
        let mut inner = self.inner.lock().await;
        if self.epoch() != epoch {
            return;
        }
        let entry = inner.entry(Self::key(connection, schema)).or_default();
        entry.columns = columns.into_iter().collect();
        entry.columns_complete = true;
    }

    /// Returns a map of table name -> list of column names.
    /// Returns Some only when the columns of all tables are cached
    /// (using a partial cache for completion would fail to suggest existing columns).
    pub async fn get_schema_map(
        &self,
        connection: &str,
        schema: &str,
    ) -> Option<BTreeMap<String, Vec<String>>> {
        let inner = self.inner.lock().await;
        let cached = inner.get(&Self::key(connection, schema))?;
        if !cached.columns_complete {
            return None;
        }
        Some(
            cached
                .columns
                .iter()
                .map(|(table, columns)| {
                    (
                        table.clone(),
                        columns.iter().map(|c| c.name.clone()).collect(),
                    )
                })
                .collect(),
        )
    }

    fn bump_epoch(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Discards the cache per (connection, schema) (for the reload button).
    pub async fn invalidate_schema(&self, connection: &str, schema: &str) {
        let mut inner = self.inner.lock().await;
        self.bump_epoch();
        inner.remove(&Self::key(connection, schema));
    }

    /// Discards the cache per connection (when switching the active schema).
    pub async fn invalidate_connection(&self, connection: &str) {
        let mut inner = self.inner.lock().await;
        self.bump_epoch();
        inner.retain(|(conn, _), _| conn != connection);
    }

    /// Discards the whole cache (when reloading settings).
    pub async fn clear(&self) {
        let mut inner = self.inner.lock().await;
        self.bump_epoch();
        inner.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    /// Creates a real SQLite pool for tests and prepares tables and views.
    async fn test_pool() -> DbPool {
        // :memory: is a separate DB per connection, so pin the pool to a single connection
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .in_memory(true),
            )
            .await
            .unwrap();
        let pool = DbPool::Sqlite(pool);
        for sql in [
            "CREATE TABLE users (id INTEGER NOT NULL, name TEXT, score REAL NOT NULL)",
            // Let AUTOINCREMENT create the internal sqlite_sequence table
            "CREATE TABLE orders (id INTEGER PRIMARY KEY AUTOINCREMENT, user_id INTEGER)",
            "CREATE VIEW user_names AS SELECT name FROM users",
        ] {
            crate::db::run_query(&pool, sql, 10, None, false, false)
                .await
                .unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn test_fetch_foreign_keys_sqlite() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .in_memory(true),
            )
            .await
            .unwrap();
        let pool = DbPool::Sqlite(pool);
        for sql in [
            "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)",
            "CREATE TABLE regions (code TEXT, country TEXT, PRIMARY KEY (code, country))",
            "CREATE TABLE products (sku TEXT PRIMARY KEY)",
            "CREATE TABLE orders (\
               id INTEGER PRIMARY KEY, \
               customer_id INTEGER REFERENCES customers(id), \
               product_sku TEXT REFERENCES products, \
               region_code TEXT, region_country TEXT, \
               note TEXT, \
               FOREIGN KEY (region_code, region_country) REFERENCES regions(code, country))",
            "CREATE TABLE lonely (id INTEGER PRIMARY KEY)",
        ] {
            crate::db::run_query(&pool, sql, 10, None, false, false)
                .await
                .unwrap();
        }
        let keys = fetch_foreign_keys(&pool, "orders").await.unwrap();
        let mut got: Vec<(&str, &str, &str)> = keys
            .iter()
            .map(|k| {
                (
                    k.column.as_str(),
                    k.ref_table.as_str(),
                    k.ref_column.as_str(),
                )
            })
            .collect();
        got.sort();
        // The composite key to regions is left out; the implicit target (REFERENCES products)
        // resolves to the parent's primary key
        assert_eq!(
            got,
            vec![
                ("customer_id", "customers", "id"),
                ("product_sku", "products", "sku"),
            ]
        );
        assert!(keys.iter().all(|k| k.ref_schema.is_none()));
        // Schema-qualified: the implicit parent key is still resolved, in that schema
        let qualified = fetch_foreign_keys(&pool, "main.orders").await.unwrap();
        let mut got: Vec<(&str, &str, Option<&str>)> = qualified
            .iter()
            .map(|k| {
                (
                    k.column.as_str(),
                    k.ref_column.as_str(),
                    k.ref_schema.as_deref(),
                )
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("customer_id", "id", Some("main")),
                ("product_sku", "sku", Some("main")),
            ]
        );
        assert!(fetch_foreign_keys(&pool, "lonely")
            .await
            .unwrap()
            .is_empty());
        // The table name is validated like fetch_columns (it is embedded in the pragma call)
        assert!(fetch_foreign_keys(&pool, "orders'); DROP TABLE x; --")
            .await
            .is_err());
    }

    #[tokio::test]
    async fn test_fetch_tables_sqlite() {
        let pool = test_pool().await;
        let tables = fetch_tables(&pool).await.unwrap();
        let names: Vec<(&str, &str)> = tables
            .iter()
            .map(|t| (t.qualified_name.as_str(), t.kind.as_str()))
            .collect();
        // Ordered by type, name. sqlite_sequence (an internal table) is not included
        assert_eq!(
            names,
            vec![
                ("orders", "table"),
                ("users", "table"),
                ("user_names", "view"),
            ]
        );
        assert!(tables.iter().all(|t| t.schema.is_none()));
        assert!(tables.iter().all(|t| t.name == t.qualified_name));
    }

    #[tokio::test]
    async fn test_fetch_columns_sqlite() {
        let pool = test_pool().await;
        let columns = fetch_columns(&pool, "users").await.unwrap();
        let summary: Vec<(&str, &str, bool)> = columns
            .iter()
            .map(|c| (c.name.as_str(), c.data_type.as_str(), c.nullable))
            .collect();
        assert_eq!(
            summary,
            vec![
                ("id", "INTEGER", false),
                ("name", "TEXT", true),
                ("score", "REAL", false),
            ]
        );

        // Columns of a view can also be fetched
        let columns = fetch_columns(&pool, "user_names").await.unwrap();
        assert_eq!(columns.len(), 1);
        assert_eq!(columns[0].name, "name");

        // A nonexistent table is an error
        let err = fetch_columns(&pool, "missing_table").await.unwrap_err();
        assert!(err.to_string().contains("Table not found"));
    }

    #[tokio::test]
    async fn test_fetch_columns_rejects_invalid_table_name() {
        let pool = test_pool().await;
        // Names that cannot be read as [schema.]table are refused before any SQL runs
        for name in [
            "users\"); DROP TABLE users; --",
            "users'; --",
            "a\"b",
            "a.b.c",
            "",
        ] {
            let err = fetch_columns(&pool, name).await.unwrap_err();
            assert!(
                err.to_string().contains("Invalid table name"),
                "expected rejection for {name:?}, got: {err}"
            );
        }
        // Readable names are bound, never embedded: a quoted name full of SQL is just a table
        // that does not exist, and the real table is left intact
        let err = fetch_columns(&pool, "\"users\"\"); DROP TABLE users; --\"")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Table not found"), "{err}");
        assert!(fetch_columns(&pool, "1users").await.is_err());
        assert!(fetch_columns(&pool, "users").await.is_ok());
    }

    #[tokio::test]
    async fn test_fetch_all_columns_sqlite() {
        let pool = test_pool().await;
        let map = fetch_all_columns(&pool).await.unwrap();
        let keys: Vec<&str> = map.keys().map(|k| k.as_str()).collect();
        assert_eq!(keys, vec!["orders", "user_names", "users"]);
        let users: Vec<&str> = map["users"].iter().map(|c| c.name.as_str()).collect();
        assert_eq!(users, vec!["id", "name", "score"]);
        assert_eq!(map["orders"].len(), 2);
    }

    #[tokio::test]
    async fn test_stale_catalog_read_is_not_cached_after_invalidation() {
        let cache = SchemaCache::default();
        let columns = || {
            BTreeMap::from([(
                "users".to_string(),
                vec![ColumnInfo {
                    name: "id".into(),
                    data_type: "int".into(),
                    nullable: false,
                }],
            )])
        };
        // A read that started before an invalidation is dropped
        let epoch = cache.epoch();
        cache.invalidate_schema("conn1", "db1").await;
        cache
            .put_all_columns_if_current("conn1", "db1", columns(), epoch)
            .await;
        assert!(cache.get_schema_map("conn1", "db1").await.is_none());
        // A read that started after it is stored
        let epoch = cache.epoch();
        cache
            .put_all_columns_if_current("conn1", "db1", columns(), epoch)
            .await;
        assert!(cache.get_schema_map("conn1", "db1").await.is_some());
    }

    #[tokio::test]
    async fn test_schema_cache() {
        let cache = SchemaCache::default();
        let table = TableInfo {
            name: "users".into(),
            schema: None,
            kind: "table".into(),
            qualified_name: "users".into(),
        };
        let column = ColumnInfo {
            name: "id".into(),
            data_type: "INTEGER".into(),
            nullable: false,
        };

        // An empty cache is None
        assert!(cache.get_tables("conn1", "db1").await.is_none());
        assert!(cache.get_columns("conn1", "db1", "users").await.is_none());
        assert!(cache.get_schema_map("conn1", "db1").await.is_none());

        cache.put_tables("conn1", "db1", &[table.clone()]).await;
        cache
            .put_columns("conn1", "db1", "users", &[column.clone()])
            .await;
        assert_eq!(
            cache.get_tables("conn1", "db1").await,
            Some(vec![table.clone()])
        );
        assert_eq!(
            cache.get_columns("conn1", "db1", "users").await,
            Some(vec![column.clone()])
        );
        // No hit if the schema or connection differs
        assert!(cache.get_tables("conn1", "db2").await.is_none());
        assert!(cache.get_tables("conn2", "db1").await.is_none());

        // A partial cache (columns_complete not set) does not return a schema_map
        assert!(cache.get_schema_map("conn1", "db1").await.is_none());
        let mut all = BTreeMap::new();
        all.insert("users".to_string(), vec![column.clone()]);
        cache.put_all_columns("conn1", "db1", all).await;
        let map = cache.get_schema_map("conn1", "db1").await.unwrap();
        assert_eq!(map["users"], vec!["id".to_string()]);
        // A name looked up for the TABLES pane (quoted) does not become a completion table
        cache
            .put_columns("conn1", "db1", "\"public\".\"User\"", &[column.clone()])
            .await;
        let map = cache.get_schema_map("conn1", "db1").await.unwrap();
        assert_eq!(map.keys().collect::<Vec<_>>(), vec!["users"]);

        // Discard per schema
        cache.put_tables("conn1", "db2", &[table.clone()]).await;
        cache.invalidate_schema("conn1", "db1").await;
        assert!(cache.get_tables("conn1", "db1").await.is_none());
        assert!(cache.get_tables("conn1", "db2").await.is_some());

        // Discard per connection (other connections remain)
        cache.put_tables("conn2", "db1", &[table.clone()]).await;
        cache.invalidate_connection("conn1").await;
        assert!(cache.get_tables("conn1", "db2").await.is_none());
        assert!(cache.get_tables("conn2", "db1").await.is_some());

        // Discard everything
        cache.clear().await;
        assert!(cache.get_tables("conn2", "db1").await.is_none());
    }

    /// Names that are not simple identifiers (CYBERNEURA-DEV-1586): the TABLES pane's
    /// qualified_name goes back into the column / key lookups, `\d` and `\d+` take the quoted
    /// form, and the foreign keys (also the implicit one to a parent's primary key) resolve.
    #[tokio::test]
    async fn test_unusual_table_names_sqlite() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .in_memory(true),
            )
            .await
            .unwrap();
        let pool = DbPool::Sqlite(pool);
        for sql in [
            "CREATE TABLE \"order-items\" (sku TEXT PRIMARY KEY, title TEXT)",
            "CREATE TABLE \"顧客\" (id INTEGER PRIMARY KEY, \"名前\" TEXT NOT NULL)",
            "CREATE TABLE \"Order Details\" (\
               id INTEGER PRIMARY KEY, \
               customer_id INTEGER REFERENCES \"顧客\"(id), \
               sku TEXT REFERENCES \"order-items\")",
            "CREATE TABLE \"it's\" (id INTEGER PRIMARY KEY)",
        ] {
            crate::db::run_query(&pool, sql, 10, None, false, false)
                .await
                .unwrap();
        }
        let tables = fetch_tables(&pool).await.unwrap();
        let mut names: Vec<&str> = tables.iter().map(|t| t.qualified_name.as_str()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "\"Order Details\"",
                "\"it's\"",
                "\"order-items\"",
                "\"顧客\""
            ]
        );
        for table in &tables {
            let columns = fetch_columns(&pool, &table.qualified_name).await.unwrap();
            assert!(!columns.is_empty(), "{}", table.qualified_name);
            let pk = fetch_primary_keys(&pool, &table.qualified_name)
                .await
                .unwrap();
            assert_eq!(pk.len(), 1, "{}", table.qualified_name);
        }
        let columns = fetch_columns(&pool, "\"顧客\"").await.unwrap();
        assert_eq!(columns[1].name, "名前");
        assert!(!columns[1].nullable);
        // Unquoted names without spaces work too, and the main schema can be named
        assert_eq!(fetch_columns(&pool, "order-items").await.unwrap().len(), 2);
        assert_eq!(fetch_columns(&pool, "main.顧客").await.unwrap().len(), 2);
        assert_eq!(
            fetch_primary_keys(&pool, "order-items").await.unwrap(),
            vec!["sku"]
        );
        let mut keys: Vec<(String, String, String)> =
            fetch_foreign_keys(&pool, "\"Order Details\"")
                .await
                .unwrap()
                .into_iter()
                .map(|k| (k.column, k.ref_table, k.ref_column))
                .collect();
        keys.sort();
        assert_eq!(
            keys,
            vec![
                ("customer_id".into(), "顧客".into(), "id".into()),
                ("sku".into(), "order-items".into(), "sku".into()),
            ]
        );
        assert!(fetch_columns(&pool, "\"missing table\"").await.is_err());
        // The meta commands, through the read-only guard
        let result = crate::db::run_query(&pool, "\\d \"Order Details\"", 50, None, true, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 3);
        let result = crate::db::run_query(&pool, "\\d+ \"Order Details\"", 50, None, true, false)
            .await
            .unwrap();
        let kinds: Vec<String> = result
            .rows
            .iter()
            .map(|row| row[0].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(kinds.contains(&"table".to_string()), "{kinds:?}");
        assert_eq!(
            kinds.iter().filter(|k| *k == "foreign key").count(),
            2,
            "{kinds:?}"
        );
        let result = crate::db::run_query(&pool, "\\d+ \"it's\"", 50, None, true, false)
            .await
            .unwrap();
        assert!(result.row_count >= 1);
    }

    /// PostgreSQL: mixed-case and spaced names (`"User"`, `"Order Details"`) next to a
    /// lower-case `user`, which `'User'::regclass` used to find instead. Runs only with
    /// QUERYFOLIO_TEST_PG_URL.
    #[tokio::test]
    async fn test_unusual_table_names_postgres() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let raw = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let schema = format!("qf_1586_{}", std::process::id());
        for sql in [
            format!("CREATE SCHEMA {schema}"),
            format!("CREATE TABLE {schema}.\"User\" (id INTEGER PRIMARY KEY, \"Name\" TEXT)"),
            format!("CREATE TABLE {schema}.\"user\" (uid INTEGER PRIMARY KEY)"),
            format!(
                "CREATE TABLE {schema}.\"Order Details\" (\
                   id INTEGER PRIMARY KEY, \
                   user_id INTEGER REFERENCES {schema}.\"User\"(id))"
            ),
            format!("CREATE TABLE {schema}.\"it's\\x\" (id INTEGER PRIMARY KEY)"),
        ] {
            sqlx::query(AssertSqlSafe(sql)).execute(&raw).await.unwrap();
        }
        let pool = DbPool::Postgres(raw.clone());
        let tables: Vec<TableInfo> = fetch_tables(&pool)
            .await
            .unwrap()
            .into_iter()
            .filter(|t| t.schema.as_deref() == Some(schema.as_str()))
            .collect();
        let mut names: Vec<String> = tables.iter().map(|t| t.qualified_name.clone()).collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                format!("{schema}.\"Order Details\""),
                format!("{schema}.\"User\""),
                format!("{schema}.\"it's\\x\""),
                format!("{schema}.user"),
            ]
        );
        let column_names = |columns: Vec<ColumnInfo>| -> Vec<String> {
            columns.into_iter().map(|c| c.name).collect()
        };
        // The qualified_name finds its own table, not the lower-case one
        let user = format!("{schema}.\"User\"");
        assert_eq!(
            column_names(fetch_columns(&pool, &user).await.unwrap()),
            vec!["id", "Name"]
        );
        // Unquoted parts are folded the way PostgreSQL folds identifiers
        assert_eq!(
            column_names(
                fetch_columns(&pool, &format!("{schema}.User"))
                    .await
                    .unwrap()
            ),
            vec!["uid"]
        );
        // The TABLES pane's schema-qualified, quoted form
        assert_eq!(
            column_names(
                fetch_columns(&pool, &format!("\"{schema}\".\"User\""))
                    .await
                    .unwrap()
            ),
            vec!["id", "Name"]
        );
        assert_eq!(
            column_names(
                fetch_columns(&pool, &format!("{schema}.USER"))
                    .await
                    .unwrap()
            ),
            vec!["uid"]
        );
        assert_eq!(fetch_primary_keys(&pool, &user).await.unwrap(), vec!["id"]);
        for table in &tables {
            assert!(!fetch_columns(&pool, &table.qualified_name)
                .await
                .unwrap()
                .is_empty());
            assert_eq!(
                fetch_primary_keys(&pool, &table.qualified_name)
                    .await
                    .unwrap()
                    .len(),
                1,
                "{}",
                table.qualified_name
            );
        }
        let details = format!("{schema}.\"Order Details\"");
        let keys = fetch_foreign_keys(&pool, &details).await.unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].column, "user_id");
        assert_eq!(keys[0].ref_schema.as_deref(), Some(schema.as_str()));
        assert_eq!(keys[0].ref_table, "User");
        assert!(fetch_columns(&pool, &format!("{schema}.\"missing\""))
            .await
            .is_err());
        // Not on the search_path: an unqualified name does not reach it
        assert!(fetch_columns(&pool, "\"User\"").await.is_err());
        // The meta commands, through the read-only guard
        let result = crate::db::run_query(&pool, &format!("\\d {user}"), 50, None, true, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 2);
        let result = crate::db::run_query(
            &pool,
            &format!("\\d+ \"{schema}\".\"Order Details\""),
            50,
            None,
            true,
            false,
        )
        .await
        .unwrap();
        let kinds: Vec<String> = result
            .rows
            .iter()
            .map(|row| row[0].as_str().unwrap_or_default().to_string())
            .collect();
        assert!(kinds.contains(&"foreign key".to_string()), "{kinds:?}");
        assert!(kinds.contains(&"primary key".to_string()), "{kinds:?}");
        let result = crate::db::run_query(
            &pool,
            &format!("\\d+ {schema}.\"it's\\x\""),
            50,
            None,
            true,
            false,
        )
        .await
        .unwrap();
        assert!(result.row_count >= 1);
        // A missing table is PostgreSQL's own error, not an empty result
        let err = crate::db::run_query(
            &pool,
            &format!("\\d+ {schema}.\"missing\""),
            50,
            None,
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&raw)
            .await
            .unwrap();
    }
}
