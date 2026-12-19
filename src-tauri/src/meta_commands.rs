use crate::db::Engine;
use crate::error::AppError;

/// The result of interpreting a meta command.
#[derive(Debug, PartialEq, Eq)]
pub enum MetaCommand {
    /// Converted into a catalog query SQL (executed as is)
    Sql(String),
    /// `\c <schema>` — switches the active schema (database).
    /// It changes connection state rather than running SQL, so lib.rs handles it before execution.
    Connect(String),
}

/// Interprets psql-style meta commands (\l, \dt, etc.) and `USE <database>`.
///
/// Most of them are translated into read-only catalog query SQL. Only `\c <schema>` and
/// `USE <database>` return MetaCommand::Connect, which represents switching the active schema
/// rather than SQL.
/// Other stateful commands such as \i (run a file) are out of scope.
/// Returns None if the input is neither a meta command nor `USE`, and an error for an
/// unsupported meta command.
pub fn translate(engine: Engine, input: &str) -> Result<Option<MetaCommand>, AppError> {
    if let Some(command) = translate_use(engine, input)? {
        return Ok(Some(command));
    }
    let trimmed = input.trim();
    if !trimmed.starts_with('\\') {
        return Ok(None);
    }
    // psql-style meta commands are for SQL engines only
    // (DynamoDB uses PartiQL, which is SQL-like but has no catalog query SQL, so it is excluded)
    if matches!(
        engine,
        Engine::Redis | Engine::Elasticsearch | Engine::DynamoDb
    ) {
        return Err(AppError::Config(
            "Meta commands (\\...) are not supported for this engine".into(),
        ));
    }
    // Ignore a trailing semicolon so that it still works when added out of SQL habit
    let trimmed = trimmed.trim_end_matches(|c: char| c == ';' || c.is_whitespace());
    // A bracketed SQL Server database name (`\c [Sales Data]`) may contain whitespace, so read
    // it as a single identifier before splitting on whitespace
    if engine == Engine::MsSql {
        if let Some(connect) = translate_bracketed_connect(trimmed)? {
            return Ok(Some(connect));
        }
    }
    let mut parts = trimmed.split_whitespace();
    let command = parts.next().unwrap_or("");

    // \c is handled first, common to all engines (it changes connection state instead of converting to SQL)
    if matches!(command, "\\c" | "\\connect") {
        let arg = parts.next();
        // arg has been consumed, so what remains are tokens after the database name
        let extra: Vec<&str> = parts.collect();
        return Ok(Some(MetaCommand::Connect(parse_connect_arg(
            engine, command, arg, &extra,
        )?)));
    }

    // The rest of the line is the argument: a quoted table name may contain spaces
    // (`\d+ "Order Details"`). parse_table_ref refuses anything after the name
    let rest = trimmed[command.len()..].trim();
    let arg = (!rest.is_empty()).then_some(rest);
    let sql = match engine {
        Engine::Postgres => postgres_meta(command, arg)?,
        Engine::MySql => mysql_meta(command, arg)?,
        Engine::Sqlite => sqlite_meta(command, arg)?,
        Engine::DuckDb => duckdb_meta(command, arg)?,
        Engine::MsSql => mssql_meta(command, arg)?,
        // rejected by the early return at the top
        Engine::Redis | Engine::Elasticsearch | Engine::DynamoDb => unreachable!(),
    };
    Ok(Some(MetaCommand::Sql(sql)))
}

/// Interprets `USE <database>` as switching the active schema, the same as `\c <database>`.
/// Returns None for out-of-scope input (it is executed as regular SQL).
///
/// Sending `USE` to the DB as is does not switch: MySQL's `USE` is a per-session change and
/// does not affect the next query, which lands on a different connection in the pool.
/// In addition, `USE` is not a fetch-type statement, so the readonly guard also rejects it.
/// Making it the same MetaCommand::Connect as `\c` re-creates the pool, which solves both
/// (the switch itself is not a write, so it is fine even on a readonly connection).
///
/// PostgreSQL has no `USE` statement (running it as is is a syntax error), but it is often
/// typed out of MySQL habit, so it is accepted as a switch too. sqlite / duckdb do not support
/// `\c` itself (the schema is the DB file path), so they are excluded.
/// DuckDB's `USE` works natively, so it is executed as is.
/// SQL Server's `USE` is also a per-session change, so it is treated as a switch, like MySQL
/// (there is only one connection, but the schema override must go through to keep the Database
/// field and the TABLES pane in sync).
fn translate_use(engine: Engine, input: &str) -> Result<Option<MetaCommand>, AppError> {
    if !matches!(engine, Engine::MySql | Engine::Postgres | Engine::MsSql) {
        return Ok(None);
    }
    // Keyword detection matches leading_keyword (leading comments are skipped)
    let rest = crate::db::strip_leading_comments(input);
    let keyword_end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    if !rest[..keyword_end].eq_ignore_ascii_case("use") {
        return Ok(None);
    }
    // Look only at the body, with the trailing semicolon and comment (`USE mydb; -- switch`) removed.
    // Use scan_sql's body_end so we do not rewrite each dialect's comment rules.
    // body_end is a byte position relative to input, so convert the keyword end to input-relative too
    // (the keyword itself is code, so body_end lies after it; if not, somehow, it is treated as
    // having no argument and falls on the safe side of "do not switch")
    let arg_start = input.len() - rest.len() + keyword_end;
    let body_end = crate::db::scan_sql(input, engine).body_end;
    let after = input.get(arg_start..body_end).unwrap_or("");
    // A multi-statement input like `USE db; SELECT 1` would switch and silently drop the second
    // statement, so reject it (body_end already removes the trailing semicolon, so a `;` left
    // here is evidence of a second statement)
    if after.contains(';') {
        return Err(AppError::Config(
            "USE cannot be combined with another statement \
             (run one statement at a time)"
                .into(),
        ));
    }
    // SQL Server's `USE [Sales Data]`: whitespace inside the brackets is not a separator
    if engine == Engine::MsSql && after.trim_start().starts_with('[') {
        return Ok(Some(MetaCommand::Connect(bracketed_database_name(
            after.trim_start(),
            "USE",
        )?)));
    }
    let mut parts = after.split_whitespace();
    let Some(name) = parts.next() else {
        return Err(AppError::Config(
            "USE requires a database name (usage: USE <database>)".into(),
        ));
    };
    if parts.next().is_some() {
        return Err(AppError::Config(
            "USE takes only a database name (usage: USE <database>)".into(),
        ));
    }
    let name = unquote_database_name(engine, name);
    Ok(Some(MetaCommand::Connect(
        validate_database_name(name)?.to_string(),
    )))
}

/// SQL Server's `\c [name]` / `\connect [name]`: the inside of the brackets may contain
/// whitespace and dots, so read it as an identifier before splitting on whitespace. Returns None
/// if it does not start with a bracket (handled by the normal path).
fn translate_bracketed_connect(trimmed: &str) -> Result<Option<MetaCommand>, AppError> {
    let Some((command, rest)) = trimmed.split_once(char::is_whitespace) else {
        return Ok(None);
    };
    if !matches!(command, "\\c" | "\\connect") {
        return Ok(None);
    }
    let rest = rest.trim_start();
    if !rest.starts_with('[') {
        return Ok(None);
    }
    Ok(Some(MetaCommand::Connect(bracketed_database_name(
        rest, command,
    )?)))
}

/// Reads and validates a bracketed database name (SQL Server). If anything remains after the
/// closing bracket, it is rejected as an extra argument. The contents are not embedded in SQL;
/// they are only passed to the connection option (tiberius's `database`), so the identifier
/// shape does not matter — we only check that it is non-empty, contains no control characters,
/// and is within SQL Server's identifier length (128).
fn bracketed_database_name(input: &str, command: &str) -> Result<String, AppError> {
    let Some((name, tail)) = crate::engines::mssql::parse_bracketed(input) else {
        return Err(AppError::Config(format!(
            "Invalid database name: {input} (a bracketed name must be closed with ])"
        )));
    };
    if !tail.trim().is_empty() {
        return Err(AppError::Config(format!(
            "{command} takes only a database name (usage: {command} <database>)"
        )));
    }
    if name.is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
        return Err(AppError::Config(format!("Invalid database name: [{name}]")));
    }
    Ok(name)
}

/// Strips the identifier quotes from a `USE` argument. The quote characters are `` ` `` for MySQL,
/// `"` for PostgreSQL, and `[...]` (`"` also allowed) for SQL Server. This is so that the
/// dialect-correct spelling such as `USE \`my-db\`` is accepted as is. The stripped contents are
/// validated by validate_database_name (names that use escapes inside quotes are not supported).
fn unquote_database_name(engine: Engine, name: &str) -> &str {
    if engine == Engine::MsSql {
        if let Some(inner) = name.strip_prefix('[').and_then(|n| n.strip_suffix(']')) {
            return inner;
        }
    }
    let quote = if engine == Engine::MySql { '`' } else { '"' };
    name.strip_prefix(quote)
        .and_then(|inner| inner.strip_suffix(quote))
        .unwrap_or(name)
}

/// Validates the argument of `\c <schema>`.
///
/// For sqlite / duckdb the schema is the DB file path and switching would open a different DB
/// file, so they are excluded (splitting connections in the config file is clearer).
fn parse_connect_arg(
    engine: Engine,
    command: &str,
    arg: Option<&str>,
    extra: &[&str],
) -> Result<String, AppError> {
    if matches!(engine, Engine::Sqlite | Engine::DuckDb) {
        let label = if engine == Engine::Sqlite {
            "SQLite"
        } else {
            "DuckDB"
        };
        return Err(AppError::Config(format!(
            "{command} is not supported for {label} \
             (the schema is a database file path; define another connection instead)"
        )));
    }
    let Some(name) = arg else {
        return Err(AppError::Config(format!(
            "{command} requires a database name (usage: {command} <database>)"
        )));
    };
    // psql's \c can take user / host / port after the database, but only the database can be
    // switched here. Silently ignoring them would make people think they connected as a different
    // user, so extra arguments are an error
    if !extra.is_empty() {
        return Err(AppError::Config(format!(
            "{command} takes only a database name (usage: {command} <database>). \
             Connecting as another user or host is not supported; \
             define another connection in the config instead"
        )));
    }
    Ok(validate_database_name(name)?.to_string())
}

/// Validates the database name used as the argument of `\c`.
///
/// It is a value passed to the connection options and is not embedded in SQL, but only a valid
/// identifier shape is accepted so that a typo does not break the pool.
/// Dots are not allowed (a table name may be `schema.table`, a database name is one part).
fn validate_database_name(name: &str) -> Result<&str, AppError> {
    let mut chars = name.chars();
    let valid = matches!(chars.next(), Some(c) if c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$' || c == '-');
    if !valid {
        return Err(AppError::Config(format!(
            "Invalid database name: {name} (only simple identifiers are supported)"
        )));
    }
    Ok(name)
}

/// One part (schema or table) of a table name, as the catalog spells it: quotes are removed
/// and doubled quote characters are undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamePart {
    pub text: String,
    /// Written in quotes. PostgreSQL folds an unquoted part to lower case (pg_name); the other
    /// engines do not look at this.
    pub quoted: bool,
}

impl NamePart {
    /// The name PostgreSQL means by this part: an unquoted identifier is folded to lower case.
    /// Like PostgreSQL's downcase_identifier in a multibyte encoding, only ASCII letters are
    /// folded (`USERS` → `users`, `Ä` stays), so this is done here rather than with `lower()`,
    /// which follows the database's locale.
    pub fn pg_name(&self) -> String {
        if self.quoted {
            self.text.clone()
        } else {
            self.text.to_ascii_lowercase()
        }
    }
}

/// A table name read by parse_table_ref: `table` or `schema.table`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableRef {
    pub schema: Option<NamePart>,
    pub table: NamePart,
}

/// The identifier quote characters parse_table_ref reads for an engine.
fn table_ref_quotes(engine: Engine) -> &'static [char] {
    match engine {
        Engine::MySql => &['`'],
        // SQLite accepts MySQL-style backquotes as well
        Engine::Sqlite => &['"', '`'],
        // SQL Server: [bracketed] as the TABLES pane shows its names, or "quoted"
        Engine::MsSql => &['[', '"'],
        _ => &['"'],
    }
}

/// Reads a table name given to `\d` / `\d+` or to the column / key lookups of schema_info
/// (the TABLES pane passes its qualified_name, cell editing the name from the SELECT).
///
/// A part is either quoted (`"Order Details"`, `` `order-items` `` on MySQL, `[Order Details]`
/// on SQL Server; a doubled closing quote inside is a literal one) or unquoted, in which case it runs to the next dot and may hold
/// any character but whitespace and quotes (`order-items`, `顧客`). At most `schema.table`.
/// Control characters are refused anywhere. The result is never pasted into SQL as is: the
/// lookups bind it, and the meta commands that must embed it go through quote_identifier /
/// the literal functions below.
pub(crate) fn parse_table_ref(engine: Engine, input: &str) -> Result<TableRef, AppError> {
    let invalid = || {
        AppError::Config(format!(
            "Invalid table name: {input} \
             (write [schema.]table; quote a name with spaces or quotes in it)"
        ))
    };
    let name = input.trim();
    if name.is_empty() || name.chars().count() > 1024 || name.chars().any(char::is_control) {
        return Err(invalid());
    }
    let quotes = table_ref_quotes(engine);
    let mut parts: Vec<NamePart> = Vec::new();
    let mut chars = name.chars().peekable();
    loop {
        let part = match chars.peek().copied() {
            Some(open) if quotes.contains(&open) => {
                chars.next();
                let q = if open == '[' { ']' } else { open };
                let mut text = String::new();
                loop {
                    match chars.next() {
                        None => return Err(invalid()),
                        Some(c) if c == q => {
                            if chars.peek() == Some(&q) {
                                chars.next();
                                text.push(q);
                            } else {
                                break;
                            }
                        }
                        Some(c) => text.push(c),
                    }
                }
                NamePart { text, quoted: true }
            }
            _ => {
                let mut text = String::new();
                while let Some(&c) = chars.peek() {
                    if c == '.' {
                        break;
                    }
                    if c.is_whitespace() || matches!(c, '"' | '`' | '\'' | '[' | ']') {
                        return Err(invalid());
                    }
                    text.push(c);
                    chars.next();
                }
                NamePart {
                    text,
                    quoted: false,
                }
            }
        };
        if part.text.is_empty() {
            return Err(invalid());
        }
        parts.push(part);
        match chars.next() {
            None => break,
            Some('.') if parts.len() < 2 => continue,
            Some(_) => return Err(invalid()),
        }
    }
    let table = parts.pop().ok_or_else(invalid)?;
    Ok(TableRef {
        schema: parts.pop(),
        table,
    })
}

/// Quotes an identifier with `quote`, doubling the quote character inside (`"a""b"`,
/// `` `a``b` ``). Valid for PostgreSQL / SQLite / DuckDB (`"`) and MySQL (`` ` ``).
pub(crate) fn quote_identifier(name: &str, quote: char) -> String {
    let doubled: String = [quote, quote].iter().collect();
    format!("{quote}{}{quote}", name.replace(quote, &doubled))
}

/// `schema.table` with every part quoted.
fn quote_table_ref(table: &TableRef, quote: char) -> String {
    match &table.schema {
        Some(schema) => format!(
            "{}.{}",
            quote_identifier(&schema.text, quote),
            quote_identifier(&table.table.text, quote)
        ),
        None => quote_identifier(&table.table.text, quote),
    }
}

/// A string literal for SQLite / DuckDB: neither reads backslash escapes in '…', so doubling
/// the quote is the whole escaping.
fn sqlite_string_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// A PostgreSQL text literal. With standard_conforming_strings = off a backslash in '…' is an
/// escape, so a value with one is written as E'…' with doubled backslashes, which reads the
/// same in either mode (the frontend's quoteString does the same).
pub(crate) fn pg_string_literal(s: &str) -> String {
    let quoted = s.replace('\'', "''");
    if s.contains('\\') {
        format!("E'{}'", quoted.replace('\\', "\\\\"))
    } else {
        format!("'{quoted}'")
    }
}

/// An SQL expression for the oid of the relation a TableRef names in PostgreSQL, NULL if there
/// is none. `table` / `schema` are SQL text expressions holding NamePart::pg_name of the two
/// parts (`$1::text` when they are bound, pg_string_literal otherwise).
///
/// The catalog is read with the names as values, the way PostgreSQL resolves the identifiers:
/// quoted parts as written, unquoted ones folded (so `\d USERS` finds `users`, and `"User"`,
/// which earlier went through `'User'::regclass` and became `user`, finds the table created as
/// `"User"`). Without a schema, only a relation visible on the search_path counts, as with an
/// unqualified name in SQL. Nothing is parsed as an identifier, so no name needs to be a
/// simple one.
pub(crate) fn pg_relation_oid_sql(table: &str, schema: Option<&str>) -> String {
    let schema_match = match schema {
        None => "pg_catalog.pg_table_is_visible(c.oid)".to_string(),
        Some(schema) => format!("n.nspname = {schema}"),
    };
    format!(
        "(SELECT c.oid FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relname = {table} AND {schema_match} LIMIT 1)"
    )
}

/// pg_relation_oid_sql with the names embedded as literals (the meta commands run as plain
/// SQL). When nothing is found, the name as typed is cast to regclass so the result is
/// PostgreSQL's own "relation does not exist" error instead of an empty result. The cast is of
/// a text value, evaluated only when COALESCE gets to it; a literal `'x'::regclass` would be
/// resolved when the statement is parsed and fail even when the lookup succeeds.
fn pg_meta_relation_oid(table: &TableRef, input: &str) -> String {
    let name = pg_string_literal(&table.table.pg_name());
    let schema = table
        .schema
        .as_ref()
        .map(|s| pg_string_literal(&s.pg_name()));
    let lookup = pg_relation_oid_sql(&name, schema.as_deref());
    format!(
        "COALESCE({lookup}, CAST({}::text AS regclass))",
        pg_string_literal(input.trim())
    )
}

/// `\\d+` without a table name. psql lists all relations with extra columns there; here
/// `\\d+` only shows one table's definition, so say what is missing instead of "unsupported".
fn definition_needs_table() -> AppError {
    AppError::Config("\\d+ requires a table name (usage: \\d+ <table>)".into())
}

fn unsupported(command: &str, supported: &str) -> AppError {
    AppError::Config(format!(
        "Unsupported meta command: {command} (supported: {supported})"
    ))
}

fn postgres_meta(command: &str, arg: Option<&str>) -> Result<String, AppError> {
    let sql = match (command, arg) {
        ("\\l" | "\\list", _) => "SELECT d.datname AS name, \
             pg_catalog.pg_get_userbyid(d.datdba) AS owner, \
             pg_catalog.pg_encoding_to_char(d.encoding) AS encoding, \
             d.datcollate AS collate, d.datctype AS ctype \
             FROM pg_catalog.pg_database d \
             WHERE d.datistemplate = false ORDER BY 1"
            .to_string(),
        ("\\dt", _) => relation_list_sql("('r','p')"),
        ("\\dv", _) => relation_list_sql("('v','m')"),
        ("\\d", None) => relation_list_sql("('r','p','v','m','S')"),
        ("\\d", Some(name)) => {
            let rel = pg_meta_relation_oid(&parse_table_ref(Engine::Postgres, name)?, name);
            format!(
                "SELECT a.attname AS column, \
                 pg_catalog.format_type(a.atttypid, a.atttypmod) AS type, \
                 CASE WHEN a.attnotnull THEN 'not null' ELSE '' END AS nullable, \
                 pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS default \
                 FROM pg_catalog.pg_attribute a \
                 LEFT JOIN pg_catalog.pg_attrdef d \
                   ON a.attrelid = d.adrelid AND a.attnum = d.adnum \
                 WHERE a.attrelid = {rel} \
                   AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum"
            )
        }
        ("\\d+", Some(name)) => {
            postgres_definition_sql(&parse_table_ref(Engine::Postgres, name)?, name)
        }
        ("\\d+", None) => return Err(definition_needs_table()),
        ("\\dn", _) => "SELECT n.nspname AS name, \
             pg_catalog.pg_get_userbyid(n.nspowner) AS owner \
             FROM pg_catalog.pg_namespace n \
             WHERE n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
             ORDER BY 1"
            .to_string(),
        ("\\du", _) => "SELECT r.rolname AS role_name, r.rolsuper AS superuser, \
             r.rolcreaterole AS create_role, r.rolcreatedb AS create_db, \
             r.rolcanlogin AS can_login \
             FROM pg_catalog.pg_roles r ORDER BY 1"
            .to_string(),
        _ => {
            return Err(unsupported(
                command,
                "\\l \\list \\dt \\dv \\dn \\du \\d [table] \\d+ <table> \\c <database>",
            ));
        }
    };
    Ok(sql)
}

/// `\d+ <table>` for PostgreSQL: indexes, constraints (primary key / unique / foreign key /
/// check / exclusion), the foreign keys of other tables that reference this one, and for a
/// view its definition, as one result of kind / name / definition.
///
/// PostgreSQL has no function that returns a CREATE TABLE statement, so the definition is
/// assembled from the catalog functions psql itself uses (pg_get_indexdef /
/// pg_get_constraintdef / pg_get_viewdef). The columns are what `\d <table>` already shows.
///
/// The relation is looked up by pg_meta_relation_oid the way psql reads the name: a quoted part
/// as written (the TABLES pane quotes every part, so a table created as "Users" is not confused
/// with a `users` that also exists), an unquoted one folded (`\d+ USERS` finds `users`).
fn postgres_definition_sql(table: &TableRef, input: &str) -> String {
    let rel = pg_meta_relation_oid(table, input);
    format!(
        "SELECT d.kind, d.name, d.definition \
         FROM (SELECT {rel} AS rel) t \
         CROSS JOIN LATERAL (\
           SELECT 0 AS ord, 'view' AS kind, c.relname::text AS name, \
             pg_catalog.pg_get_viewdef(c.oid, true) AS definition \
           FROM pg_catalog.pg_class c \
           WHERE c.oid = t.rel AND c.relkind IN ('v','m') \
           UNION ALL \
           SELECT 1, 'index', ic.relname::text, pg_catalog.pg_get_indexdef(x.indexrelid) \
           FROM pg_catalog.pg_index x \
           JOIN pg_catalog.pg_class ic ON ic.oid = x.indexrelid \
           WHERE x.indrelid = t.rel \
           UNION ALL \
           SELECT 2, CASE con.contype WHEN 'p' THEN 'primary key' WHEN 'u' THEN 'unique' \
               WHEN 'f' THEN 'foreign key' WHEN 'c' THEN 'check' WHEN 'x' THEN 'exclusion' \
               ELSE con.contype::text END, \
             con.conname::text, pg_catalog.pg_get_constraintdef(con.oid) \
           FROM pg_catalog.pg_constraint con \
           WHERE con.conrelid = t.rel \
           UNION ALL \
           SELECT 3, 'referenced by', con.conname::text, \
             con.conrelid::regclass::text || ': ' || pg_catalog.pg_get_constraintdef(con.oid) \
           FROM pg_catalog.pg_constraint con \
           WHERE con.confrelid = t.rel AND con.contype = 'f'\
         ) d \
         ORDER BY d.ord, d.kind, d.name"
    )
}

/// Postgres relation listing SQL (narrowed by a set of relkind).
fn relation_list_sql(relkinds: &str) -> String {
    format!(
        "SELECT n.nspname AS schema, c.relname AS name, \
         CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' \
           WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' \
           WHEN 'S' THEN 'sequence' ELSE c.relkind::text END AS type, \
         pg_catalog.pg_get_userbyid(c.relowner) AS owner \
         FROM pg_catalog.pg_class c \
         JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
         WHERE c.relkind IN {relkinds} \
           AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
         ORDER BY 1, 2"
    )
}

fn mysql_meta(command: &str, arg: Option<&str>) -> Result<String, AppError> {
    let sql = match (command, arg) {
        ("\\l" | "\\list", _) => "SHOW DATABASES".to_string(),
        // SHOW TABLES includes views too, so \dt narrows to base tables
        ("\\dt", _) => "SHOW FULL TABLES WHERE Table_type = 'BASE TABLE'".to_string(),
        ("\\d", None) => "SHOW TABLES".to_string(),
        ("\\dv", _) => "SHOW FULL TABLES WHERE Table_type = 'VIEW'".to_string(),
        ("\\d", Some(name)) => {
            // Quote schema.table as `schema`.`table`
            format!(
                "DESCRIBE {}",
                quote_table_ref(&parse_table_ref(Engine::MySql, name)?, '`')
            )
        }
        // The CREATE statement carries the indexes and foreign keys (for a view: CREATE VIEW)
        ("\\d+", Some(name)) => format!(
            "SHOW CREATE TABLE {}",
            quote_table_ref(&parse_table_ref(Engine::MySql, name)?, '`')
        ),
        ("\\d+", None) => return Err(definition_needs_table()),
        ("\\du", _) => {
            "SELECT User AS user, Host AS host FROM mysql.user ORDER BY 1, 2".to_string()
        }
        _ => {
            return Err(unsupported(
                command,
                "\\l \\list \\dt \\dv \\du \\d [table] \\d+ <table> \\c <database>",
            ));
        }
    };
    Ok(sql)
}

fn sqlite_meta(command: &str, arg: Option<&str>) -> Result<String, AppError> {
    let sql = match (command, arg) {
        ("\\l" | "\\list", _) => "PRAGMA database_list".to_string(),
        ("\\dt", _) => "SELECT name, type FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name"
            .to_string(),
        ("\\dv", _) => "SELECT name, type FROM sqlite_master \
             WHERE type = 'view' ORDER BY name"
            .to_string(),
        ("\\d", None) => "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' \
             ORDER BY type, name"
            .to_string(),
        ("\\d", Some(name)) => {
            let table = parse_table_ref(Engine::Sqlite, name)?;
            format!(
                "SELECT * FROM {}",
                sqlite_pragma_call("pragma_table_info", &table)
            )
        }
        ("\\d+", Some(name)) => sqlite_definition_sql(&parse_table_ref(Engine::Sqlite, name)?),
        ("\\d+", None) => return Err(definition_needs_table()),
        _ => {
            return Err(unsupported(
                command,
                "\\l \\list \\dt \\dv \\d [table] \\d+ <table>",
            ));
        }
    };
    Ok(sql)
}

/// `\d+ <table>` for SQLite: the CREATE statements of the table (or view), its indexes and
/// triggers from sqlite_master, followed by its foreign keys (`pragma_foreign_key_list`), as
/// one result of kind / name / definition.
///
/// Indexes SQLite creates by itself for PRIMARY KEY / UNIQUE (`sqlite_autoindex_*`) have no
/// SQL; they are listed with a NULL definition so that the unique constraints stay visible.
/// `schema.table` reads that attached database's sqlite_master. Names are compared with
/// NOCASE, as SQLite itself does. `pragma_foreign_key_list` returns one row per column, so
/// the rows of one constraint (same `id`) are put back together in `seq` order: a composite
/// key is one foreign key, not several.
fn sqlite_definition_sql(table: &TableRef) -> String {
    let master = match &table.schema {
        Some(schema) => format!("{}.sqlite_master", quote_identifier(&schema.text, '"')),
        None => "sqlite_master".to_string(),
    };
    let foreign_keys = sqlite_pragma_call("pragma_foreign_key_list", table);
    let name = sqlite_string_literal(&table.table.text);
    format!(
        "SELECT d.kind, d.name, d.definition FROM (\
           SELECT CASE m.type WHEN 'table' THEN 0 WHEN 'view' THEN 0 WHEN 'index' THEN 1 \
               ELSE 2 END AS ord, \
             m.type AS kind, m.name AS name, m.sql AS definition \
           FROM {master} m WHERE m.tbl_name = {name} COLLATE NOCASE \
           UNION ALL \
           SELECT 3, 'foreign key', group_concat(f.\"from\", ', '), \
             'FOREIGN KEY (' || group_concat(f.\"from\", ', ') || ') REFERENCES ' || \
             f.\"table\" || \
             CASE WHEN count(f.\"to\") = 0 THEN '' \
               ELSE ' (' || group_concat(f.\"to\", ', ') || ')' END || \
             ' ON UPDATE ' || f.on_update || ' ON DELETE ' || f.on_delete \
           FROM (SELECT * FROM {foreign_keys} ORDER BY id, seq) f GROUP BY f.id\
         ) d ORDER BY d.ord, d.name"
    )
}

/// A call of an SQLite pragma table-valued function on a table (`pragma_table_info('t')`,
/// `pragma_table_info('t', 'aux')`); the schema is its own argument, a "schema.table" name
/// would be read as one table name.
fn sqlite_pragma_call(function: &str, table: &TableRef) -> String {
    let name = sqlite_string_literal(&table.table.text);
    match &table.schema {
        Some(schema) => format!(
            "{function}({name}, {})",
            sqlite_string_literal(&schema.text)
        ),
        None => format!("{function}({name})"),
    }
}

/// DuckDB has both information_schema and PRAGMA (sqlite-compatible).
/// Listings use information_schema and column definitions use pragma_table_info (a SELECT, so the agent guard accepts it).
fn duckdb_meta(command: &str, arg: Option<&str>) -> Result<String, AppError> {
    let sql = match (command, arg) {
        ("\\l" | "\\list", _) => "PRAGMA database_list".to_string(),
        ("\\dt", _) => "SELECT table_schema AS schema, table_name AS name, \
             'table' AS type FROM information_schema.tables \
             WHERE table_type = 'BASE TABLE' ORDER BY 1, 2"
            .to_string(),
        ("\\dv", _) => "SELECT table_schema AS schema, table_name AS name, \
             'view' AS type FROM information_schema.tables \
             WHERE table_type = 'VIEW' ORDER BY 1, 2"
            .to_string(),
        ("\\dn", _) => "SELECT schema_name AS name \
             FROM information_schema.schemata ORDER BY 1"
            .to_string(),
        ("\\d", None) => "SELECT table_schema AS schema, table_name AS name, \
             lower(table_type) AS type FROM information_schema.tables \
             ORDER BY 1, 2"
            .to_string(),
        ("\\d", Some(name)) => {
            // table_info parses its argument as a (quoted) qualified name
            let table = parse_table_ref(Engine::DuckDb, name)?;
            format!(
                "SELECT * FROM pragma_table_info({})",
                sqlite_string_literal(&quote_table_ref(&table, '"'))
            )
        }
        ("\\d+", Some(name)) => duckdb_definition_sql(&parse_table_ref(Engine::DuckDb, name)?),
        ("\\d+", None) => return Err(definition_needs_table()),
        _ => {
            return Err(unsupported(
                command,
                "\\l \\list \\dt \\dv \\dn \\d [table] \\d+ <table>",
            ));
        }
    };
    Ok(sql)
}

/// `\d+ <table>` for DuckDB: the CREATE statement of the table (or view) from duckdb_tables()
/// / duckdb_views(), its indexes from duckdb_indexes() and its constraints (primary key /
/// unique / foreign key / check / not null) from duckdb_constraints(), as one result of
/// kind / name / definition.
///
/// A name without a schema means the `main` schema, like everywhere else in the DuckDB engine
/// (engines/duckdb.rs split_qualified: the TABLES pane leaves `main` out of the qualified
/// name). Only the current database is searched (an attached database can hold a table of
/// the same name). DuckDB identifiers are case-insensitive while the catalog functions
/// return them as created, so the names are compared in lower case.
fn duckdb_definition_sql(table: &TableRef) -> String {
    let schema = table.schema.as_ref().map_or("main", |s| s.text.as_str());
    let scope = format!(
        "database_name = current_database() AND lower(schema_name) = lower({})",
        sqlite_string_literal(schema)
    );
    let table = format!("lower({})", sqlite_string_literal(&table.table.text));
    format!(
        "SELECT d.kind, d.name, d.definition FROM (\
           SELECT 0 AS ord, 'table' AS kind, table_name AS name, sql AS definition \
           FROM duckdb_tables() WHERE {scope} AND lower(table_name) = {table} \
           UNION ALL \
           SELECT 0, 'view', view_name, sql \
           FROM duckdb_views() WHERE {scope} AND lower(view_name) = {table} \
           UNION ALL \
           SELECT 1, 'index', index_name, sql \
           FROM duckdb_indexes() WHERE {scope} AND lower(table_name) = {table} \
           UNION ALL \
           SELECT 2, lower(constraint_type), array_to_string(constraint_column_names, ', '), \
             constraint_text \
           FROM duckdb_constraints() WHERE {scope} AND lower(table_name) = {table}\
         ) d ORDER BY d.ord, d.kind, d.name"
    )
}

/// SQL Server has both INFORMATION_SCHEMA (ANSI) and the sys.* catalogs.
/// Listings use INFORMATION_SCHEMA; database / schema / principal listings use sys.*.
/// The name for \d <table> may be bracketed (`[dbo].[Order Details]`, as the TABLES pane shows
/// it); its parts are embedded as N'…' literals with the quote doubled.
fn mssql_meta(command: &str, arg: Option<&str>) -> Result<String, AppError> {
    let sql = match (command, arg) {
        ("\\l" | "\\list", _) => "SELECT name, database_id, create_date, state_desc \
             FROM sys.databases ORDER BY name"
            .to_string(),
        ("\\dt", _) => "SELECT TABLE_SCHEMA AS [schema], TABLE_NAME AS name, \
             'table' AS type FROM INFORMATION_SCHEMA.TABLES \
             WHERE TABLE_TYPE = 'BASE TABLE' ORDER BY 1, 2"
            .to_string(),
        ("\\dv", _) => "SELECT TABLE_SCHEMA AS [schema], TABLE_NAME AS name, \
             'view' AS type FROM INFORMATION_SCHEMA.TABLES \
             WHERE TABLE_TYPE = 'VIEW' ORDER BY 1, 2"
            .to_string(),
        ("\\dn", _) => "SELECT name FROM sys.schemas ORDER BY name".to_string(),
        ("\\d", None) => "SELECT TABLE_SCHEMA AS [schema], TABLE_NAME AS name, \
             LOWER(TABLE_TYPE) AS type FROM INFORMATION_SCHEMA.TABLES ORDER BY 1, 2"
            .to_string(),
        ("\\d", Some(name)) => {
            let table = parse_table_ref(Engine::MsSql, name)?;
            let literal = |s: &str| format!("N'{}'", s.replace('\'', "''"));
            let schema = literal(table.schema.as_ref().map_or("dbo", |s| s.text.as_str()));
            let table = literal(&table.table.text);
            format!(
                "SELECT COLUMN_NAME AS [column], DATA_TYPE AS [type], \
                 CHARACTER_MAXIMUM_LENGTH AS [length], NUMERIC_PRECISION AS [precision], \
                 NUMERIC_SCALE AS [scale], IS_NULLABLE AS [nullable], \
                 COLUMN_DEFAULT AS [default] \
                 FROM INFORMATION_SCHEMA.COLUMNS \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {table} \
                 ORDER BY ORDINAL_POSITION"
            )
        }
        ("\\du", _) => "SELECT name, type_desc, create_date \
             FROM sys.database_principals \
             WHERE type IN ('S', 'U', 'G') AND name NOT LIKE '##%' ORDER BY name"
            .to_string(),
        _ => {
            return Err(unsupported(
                command,
                "\\l \\list \\dt \\dv \\dn \\du \\d [table] \\c <database>",
            ));
        }
    };
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// For verifying meta commands that translate to SQL. Extracts the resulting SQL.
    fn sql_of(engine: Engine, input: &str) -> String {
        match translate(engine, input).unwrap().unwrap() {
            MetaCommand::Sql(sql) => sql,
            other => panic!("expected SQL, got {other:?}"),
        }
    }

    #[test]
    fn test_trailing_semicolon_is_ignored() {
        let sql = sql_of(Engine::Postgres, "\\dt;");
        assert!(sql.contains("pg_catalog.pg_class"));
        let sql = sql_of(Engine::Postgres, "\\d users;");
        assert!(sql.contains("c.relname = 'users'"), "{sql}");
        let sql = sql_of(Engine::MySql, "\\l ;;");
        assert_eq!(sql, "SHOW DATABASES");
    }

    #[test]
    fn test_non_meta_returns_none() {
        assert!(translate(Engine::Postgres, "SELECT 1").unwrap().is_none());
        assert!(translate(Engine::MySql, "  SHOW TABLES").unwrap().is_none());
    }

    #[test]
    fn test_postgres_meta() {
        let sql = sql_of(Engine::Postgres, "\\l");
        assert!(sql.contains("pg_database"));
        let sql = sql_of(Engine::Postgres, "\\list");
        assert!(sql.contains("pg_database"));
        let sql = sql_of(Engine::Postgres, "\\dt");
        assert!(sql.contains("('r','p')"));
        let sql = sql_of(Engine::Postgres, "\\d users");
        assert!(sql.contains("c.relname = 'users'"), "{sql}");
        assert!(
            sql.contains("pg_catalog.pg_table_is_visible(c.oid)"),
            "{sql}"
        );
        let sql = sql_of(Engine::Postgres, "\\d public.users");
        assert!(sql.contains("n.nspname = 'public'"), "{sql}");
        // A literal regclass cast would be resolved at parse time
        assert!(!sql.contains("'::regclass"), "{sql}");
        let sql = sql_of(Engine::Postgres, "\\du");
        assert!(sql.contains("pg_roles"));
        let sql = sql_of(Engine::Postgres, "\\dn");
        assert!(sql.contains("pg_namespace"));
    }

    #[test]
    fn test_mysql_meta() {
        assert_eq!(
            sql_of(Engine::MySql, "\\l"),
            "SHOW DATABASES"
        );
        assert_eq!(
            sql_of(Engine::MySql, "\\dt"),
            "SHOW FULL TABLES WHERE Table_type = 'BASE TABLE'"
        );
        assert_eq!(
            sql_of(Engine::MySql, "\\d"),
            "SHOW TABLES"
        );
        assert_eq!(
            sql_of(Engine::MySql, "\\d users"),
            "DESCRIBE `users`"
        );
        assert_eq!(
            sql_of(Engine::MySql, "\\d mydb.users"),
            "DESCRIBE `mydb`.`users`"
        );
    }

    #[test]
    fn test_sqlite_meta() {
        let sql = sql_of(Engine::Sqlite, "\\dt");
        assert!(sql.contains("sqlite_master"));
        // With an ESCAPE clause so that _ is not treated as a LIKE wildcard
        assert!(sql.contains("ESCAPE"));
        assert_eq!(
            sql_of(Engine::Sqlite, "\\d users"),
            "SELECT * FROM pragma_table_info('users')"
        );
        assert_eq!(
            sql_of(Engine::Sqlite, "\\d aux.\"it's\""),
            "SELECT * FROM pragma_table_info('it''s', 'aux')"
        );
    }

    #[test]
    fn test_duckdb_meta() {
        assert_eq!(sql_of(Engine::DuckDb, "\\l"), "PRAGMA database_list");
        let sql = sql_of(Engine::DuckDb, "\\dt");
        assert!(sql.contains("information_schema.tables"));
        assert!(sql.contains("BASE TABLE"));
        let sql = sql_of(Engine::DuckDb, "\\dv");
        assert!(sql.contains("'VIEW'"));
        let sql = sql_of(Engine::DuckDb, "\\dn");
        assert!(sql.contains("schemata"));
        assert_eq!(
            sql_of(Engine::DuckDb, "\\d users"),
            "SELECT * FROM pragma_table_info('\"users\"')"
        );
        assert_eq!(
            sql_of(Engine::DuckDb, "\\d raw.\"it's \"\"x\"\"\""),
            "SELECT * FROM pragma_table_info('\"raw\".\"it''s \"\"x\"\"\"')"
        );
        // Reject arguments that could lead to injection
        assert!(translate(Engine::DuckDb, "\\d users'; DROP TABLE x; --").is_err());
        // \c is a DB file path, so reject it
        let err = translate(Engine::DuckDb, "\\c other").unwrap_err();
        assert!(err.to_string().contains("not supported for DuckDB"));
        // Unsupported command
        assert!(translate(Engine::DuckDb, "\\du").is_err());
    }

    #[test]
    fn test_mssql_meta() {
        let sql = sql_of(Engine::MsSql, "\\l");
        assert!(sql.contains("sys.databases"));
        let sql = sql_of(Engine::MsSql, "\\dt");
        assert!(sql.contains("INFORMATION_SCHEMA.TABLES"));
        assert!(sql.contains("BASE TABLE"));
        let sql = sql_of(Engine::MsSql, "\\dv");
        assert!(sql.contains("'VIEW'"));
        assert!(sql_of(Engine::MsSql, "\\dn").contains("sys.schemas"));
        assert!(sql_of(Engine::MsSql, "\\du").contains("sys.database_principals"));
        // Unqualified names are narrowed to dbo; schema.table is narrowed to that schema
        let sql = sql_of(Engine::MsSql, "\\d users");
        assert!(
            sql.contains("TABLE_SCHEMA = N'dbo' AND TABLE_NAME = N'users'"),
            "{sql}"
        );
        // Wrap all column aliases in square brackets (PRECISION etc. are T-SQL reserved words)
        for alias in [
            "[column]",
            "[type]",
            "[length]",
            "[precision]",
            "[scale]",
            "[nullable]",
            "[default]",
        ] {
            assert!(sql.contains(&format!(" AS {alias}")), "{alias}: {sql}");
        }
        let sql = sql_of(Engine::MsSql, "\\d sales.orders");
        assert!(
            sql.contains("TABLE_SCHEMA = N'sales' AND TABLE_NAME = N'orders'"),
            "{sql}"
        );
        // Bracketed names as the TABLES pane shows them, with `]]` and a quote inside
        let sql = sql_of(Engine::MsSql, "\\d [dbo].[Order's [x]]]");
        assert!(
            sql.contains("TABLE_SCHEMA = N'dbo' AND TABLE_NAME = N'Order''s [x]'"),
            "{sql}"
        );
        // Reject arguments that could lead to injection
        assert!(translate(Engine::MsSql, "\\d users'; DROP TABLE x; --").is_err());
        // \c and USE switch the database. Bracket quotes are stripped too
        assert!(matches!(
            translate(Engine::MsSql, "\\c reporting").unwrap(),
            Some(MetaCommand::Connect(ref db)) if db == "reporting"
        ));
        assert!(matches!(
            translate(Engine::MsSql, "USE [reporting];").unwrap(),
            Some(MetaCommand::Connect(ref db)) if db == "reporting"
        ));
        assert!(translate(Engine::MsSql, "USE db; SELECT 1").is_err());
        // Whitespace and dots inside brackets are not separators (a Codex review finding).
        // `]]` goes back to `]`
        for input in [
            "USE [Sales Data]",
            "\\c [Sales Data]",
            "\\connect  [Sales Data] ;",
        ] {
            assert!(
                matches!(
                    translate(Engine::MsSql, input).unwrap(),
                    Some(MetaCommand::Connect(ref db)) if db == "Sales Data"
                ),
                "{input}"
            );
        }
        assert!(matches!(
            translate(Engine::MsSql, "USE [a.b]]c]").unwrap(),
            Some(MetaCommand::Connect(ref db)) if db == "a.b]c"
        ));
        // Unclosed, extra arguments, and empty are rejected
        assert!(translate(Engine::MsSql, "USE [unclosed").is_err());
        assert!(translate(Engine::MsSql, "USE [a] extra").is_err());
        assert!(translate(Engine::MsSql, "\\c [a] [b]").is_err());
        assert!(translate(Engine::MsSql, "USE []").is_err());
        // Brackets for other engines are invalid as an identifier, as before
        assert!(translate(Engine::MySql, "USE [x]").is_err());
    }

    #[test]
    fn test_injection_is_rejected() {
        // Arguments that could lead to SQL injection are rejected
        assert!(translate(Engine::Postgres, "\\d users'; DROP TABLE x; --").is_err());
        assert!(translate(Engine::Postgres, "\\d users'||x").is_err());
        assert!(translate(Engine::MySql, "\\d \"users\"").is_err());
        assert!(translate(Engine::Sqlite, "\\d a\"b").is_err());
        assert!(translate(Engine::Postgres, "\\d a.b.c").is_err());
    }

    #[test]
    fn test_unsupported_command_is_error() {
        let err = translate(Engine::Postgres, "\\x").unwrap_err();
        assert!(err.to_string().contains("Unsupported meta command"));
        assert!(translate(Engine::MySql, "\\dn").is_err());
        assert!(translate(Engine::Sqlite, "\\du").is_err());
    }

    #[test]
    fn test_connect_meta() {
        // Both \c and \connect are interpreted as a schema switch
        assert_eq!(
            translate(Engine::Postgres, "\\c otherdb").unwrap().unwrap(),
            MetaCommand::Connect("otherdb".to_string())
        );
        assert_eq!(
            translate(Engine::MySql, "\\connect other_db;")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("other_db".to_string())
        );
        // A database name starting with a digit (which can exist in MySQL) is accepted too
        assert_eq!(
            translate(Engine::MySql, "\\c 2024_logs").unwrap().unwrap(),
            MetaCommand::Connect("2024_logs".to_string())
        );
    }

    #[test]
    fn test_connect_without_argument_is_error() {
        let err = translate(Engine::Postgres, "\\c").unwrap_err();
        assert!(err.to_string().contains("requires a database name"));
    }

    #[test]
    fn test_connect_rejects_extra_arguments() {
        // psql's `\c <db> <user>` form. We cannot switch users, so reject it
        // rather than silently switching only the database
        let err = translate(Engine::Postgres, "\\c proddb readonly_user").unwrap_err();
        assert!(err.to_string().contains("takes only a database name"));
        assert!(translate(Engine::MySql, "\\c proddb host 3306;").is_err());
    }

    #[test]
    fn test_connect_rejects_unsafe_names() {
        // It is a value passed to the connection options, so it is not SQL injection, but
        // reject anything unnatural as an identifier as a typo
        assert!(translate(Engine::Postgres, "\\c a;b").is_err());
        assert!(translate(Engine::Postgres, "\\c my.db").is_err());
        assert!(translate(Engine::MySql, "\\c `db`").is_err());
    }

    #[test]
    fn test_use_switches_database() {
        // USE is handled as the same active schema switch as \c
        // (a per-session USE would not affect the next connection in the pool)
        assert_eq!(
            translate(Engine::MySql, "USE chatbot_backend;")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("chatbot_backend".to_string())
        );
        // Mixed lower / upper case, surrounding whitespace, and newlines are the same
        assert_eq!(
            translate(Engine::MySql, "  use  2024_logs  \n")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("2024_logs".to_string())
        );
        // PostgreSQL has no USE statement, but it is typed out of MySQL habit, so accept it
        assert_eq!(
            translate(Engine::Postgres, "Use otherdb").unwrap().unwrap(),
            MetaCommand::Connect("otherdb".to_string())
        );
        // Leading comments are skipped, as in leading_keyword
        assert_eq!(
            translate(Engine::MySql, "-- switch\nUSE mydb")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("mydb".to_string())
        );
        // Trailing comments are outside the body, so ignore them too (scan_sql's body_end)
        assert_eq!(
            translate(Engine::MySql, "USE mydb; -- switch to backend")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("mydb".to_string())
        );
        assert_eq!(
            translate(Engine::Postgres, "USE mydb /* switch */")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("mydb".to_string())
        );
    }

    #[test]
    fn test_use_accepts_quoted_database_name() {
        // Dialect quoting (MySQL's `db`) is accepted as is
        assert_eq!(
            translate(Engine::MySql, "USE `my-db`").unwrap().unwrap(),
            MetaCommand::Connect("my-db".to_string())
        );
        assert_eq!(
            translate(Engine::Postgres, "USE \"mydb\"")
                .unwrap()
                .unwrap(),
            MetaCommand::Connect("mydb".to_string())
        );
        // Quotes from another dialect are not stripped, so it becomes invalid as an identifier
        assert!(translate(Engine::MySql, "USE \"mydb\"").is_err());
        assert!(translate(Engine::Postgres, "USE `mydb`").is_err());
    }

    #[test]
    fn test_use_argument_errors() {
        let err = translate(Engine::MySql, "USE").unwrap_err();
        assert!(err.to_string().contains("requires a database name"));
        assert!(translate(Engine::MySql, "USE ;").is_err());
        // A multi-statement input would switch and drop the second statement, so reject it
        let err = translate(Engine::MySql, "USE mydb; DELETE FROM t").unwrap_err();
        assert!(err.to_string().contains("one statement at a time"));
        assert!(translate(Engine::MySql, "USE mydb;DELETE FROM t").is_err());
        assert!(translate(Engine::MySql, "USE a;b").is_err());
        // Extra arguments after the database name are also rejected
        let err = translate(Engine::MySql, "USE mydb other").unwrap_err();
        assert!(err.to_string().contains("takes only a database name"));
        // MySQL executable comments are executed by the server, so do not treat them as comments
        // (we must not silently switch only and discard the contents)
        assert!(translate(Engine::MySql, "USE mydb /*! DROP TABLE t */").is_err());
        // Reject names that are unnatural as an identifier
        assert!(translate(Engine::MySql, "USE my.db").is_err());
    }

    #[test]
    fn test_use_is_not_intercepted_for_other_engines() {
        // sqlite / duckdb do not support \c itself. DuckDB's USE works natively,
        // so let it run as regular SQL (return None)
        assert!(translate(Engine::Sqlite, "USE mydb").unwrap().is_none());
        assert!(translate(Engine::DuckDb, "USE mydb").unwrap().is_none());
        assert!(translate(Engine::Redis, "USE mydb").unwrap().is_none());
        // Do not misread another identifier that starts with USE as a switch
        assert!(translate(Engine::MySql, "USER_TABLE").unwrap().is_none());
        assert!(translate(Engine::MySql, "SELECT * FROM t USE INDEX (i)")
            .unwrap()
            .is_none());
    }

    #[test]
    fn test_connect_is_rejected_for_sqlite() {
        // The sqlite schema is a DB file path, so it is not a switch target
        let err = translate(Engine::Sqlite, "\\c other").unwrap_err();
        assert!(err.to_string().contains("not supported for SQLite"));
    }

    #[test]
    fn test_definition_postgres() {
        let sql = sql_of(Engine::Postgres, "\\d+ users");
        assert!(sql.contains("c.relname = 'users'"), "{sql}");
        // Not found: the name as typed is cast at execution time for the usual error
        assert!(
            sql.contains("CAST('users'::text AS regclass)) AS rel"),
            "{sql}"
        );
        // A literal regclass cast would be resolved at parse time, whatever COALESCE picks
        assert!(!sql.contains("'::regclass"));
        assert!(sql.contains("pg_get_indexdef"));
        assert!(sql.contains("pg_get_constraintdef"));
        assert!(sql.contains("pg_get_viewdef"));
        assert!(sql.contains("con.confrelid = t.rel"));
        // Unquoted parts are folded the way PostgreSQL folds identifiers (ASCII only)
        let sql = sql_of(Engine::Postgres, "\\d+ Sales.ÄOrders;");
        assert!(sql.contains("c.relname = 'Äorders'"), "{sql}");
        assert!(sql.contains("n.nspname = 'sales'"), "{sql}");
        // Not found: the name as typed goes to the regclass cast for PostgreSQL's own error
        assert!(
            sql.contains("CAST('Sales.ÄOrders'::text AS regclass)"),
            "{sql}"
        );
        // Quoted parts are matched exactly (no folding), spaces and quotes included
        let sql = sql_of(Engine::Postgres, "\\d+ \"Public\".\"Order Details\"");
        assert!(sql.contains("c.relname = 'Order Details'"), "{sql}");
        assert!(sql.contains("n.nspname = 'Public'"), "{sql}");
        let sql = sql_of(Engine::Postgres, "\\d+ \"it's\\x\"");
        assert!(sql.contains("c.relname = E'it''s\\\\x'"), "{sql}");
        // `\d <table>` keeps listing the columns
        assert!(sql_of(Engine::Postgres, "\\d users").contains("pg_attribute"));
    }

    #[test]
    fn test_definition_mysql() {
        assert_eq!(
            sql_of(Engine::MySql, "\\d+ users"),
            "SHOW CREATE TABLE `users`"
        );
        assert_eq!(
            sql_of(Engine::MySql, "\\d+ shop.order_items ;"),
            "SHOW CREATE TABLE `shop`.`order_items`"
        );
        assert_eq!(sql_of(Engine::MySql, "\\d users"), "DESCRIBE `users`");
        assert_eq!(
            sql_of(Engine::MySql, "\\d+ `order items`"),
            "SHOW CREATE TABLE `order items`"
        );
        assert_eq!(
            sql_of(Engine::MySql, "\\d+ order-items"),
            "SHOW CREATE TABLE `order-items`"
        );
        assert_eq!(sql_of(Engine::MySql, "\\d `a``b`"), "DESCRIBE `a``b`");
    }

    #[test]
    fn test_definition_sqlite() {
        let sql = sql_of(Engine::Sqlite, "\\d+ users");
        assert!(sql.contains("FROM sqlite_master m WHERE m.tbl_name = 'users' COLLATE NOCASE"));
        assert!(sql.contains("FROM (SELECT * FROM pragma_foreign_key_list('users') ORDER BY id, seq) f GROUP BY f.id"));
        let sql = sql_of(Engine::Sqlite, "\\d+ aux.users");
        assert!(sql.contains("FROM \"aux\".sqlite_master m WHERE m.tbl_name = 'users'"));
        assert!(sql.contains("FROM pragma_foreign_key_list('users', 'aux') ORDER BY id, seq"));
        let sql = sql_of(Engine::Sqlite, "\\d+ \"a\"\"b\".\"it's\"");
        assert!(
            sql.contains("FROM \"a\"\"b\".sqlite_master m WHERE m.tbl_name = 'it''s'"),
            "{sql}"
        );
    }

    #[test]
    fn test_definition_duckdb() {
        let sql = sql_of(Engine::DuckDb, "\\d+ users");
        for source in [
            "duckdb_tables()",
            "duckdb_views()",
            "duckdb_indexes()",
            "duckdb_constraints()",
        ] {
            assert!(sql.contains(source), "{source}");
        }
        assert!(sql
            .contains("lower(schema_name) = lower('main') AND lower(table_name) = lower('users')"));
        let sql = sql_of(Engine::DuckDb, "\\d+ analytics.events");
        assert!(sql.contains(
            "lower(schema_name) = lower('analytics') AND lower(view_name) = lower('events')"
        ));
        assert!(!sql.contains("'main'"));
    }

    #[test]
    fn test_definition_rejects_unreadable_names() {
        let engines = [
            Engine::Postgres,
            Engine::MySql,
            Engine::Sqlite,
            Engine::DuckDb,
        ];
        let names = [
            "users'",
            "a.b.c",
            "a..b",
            ".users",
            "users.",
            "\"unclosed",
            "\"\"",
            "users'||(SELECT/**/1)||'",
            "users\u{7}",
            // A second statement after the name is not silently dropped into the SQL either
            "users; DROP TABLE users",
            "\"users\" extra",
            "\"x\"; DROP TABLE y; --\"",
        ];
        for engine in engines {
            for name in names {
                let err = translate(engine, &format!("\\d+ {name}")).unwrap_err();
                assert!(
                    err.to_string().contains("Invalid table name"),
                    "{name}: {err}"
                );
            }
        }
    }

    /// Names that are not simple identifiers are accepted, and whatever they contain stays
    /// inside a quoted identifier / literal: the SQL is still one read-only statement
    #[test]
    fn test_unusual_names_stay_inside_quotes() {
        let cases = [
            (Engine::Postgres, "\"x'; DROP TABLE y; --\""),
            (Engine::Postgres, "\"a\\\\'; DROP TABLE y; --\""),
            (Engine::Postgres, "public.\"User\""),
            (Engine::Postgres, "顧客"),
            (Engine::MySql, "`x``; DROP TABLE y; --`"),
            (Engine::MySql, "shop.order-items"),
            (Engine::Sqlite, "\"x'); DROP TABLE y; --\""),
            (Engine::Sqlite, "aux.\"Order Details\""),
            (Engine::Sqlite, "order-items"),
            (Engine::DuckDb, "\"x'); DROP TABLE y; --\""),
            (Engine::DuckDb, "raw.\"顧客 一覧\""),
        ];
        for (engine, name) in cases {
            for command in ["\\d", "\\d+"] {
                let input = format!("{command} {name}");
                let Ok(Some(MetaCommand::Sql(sql))) = translate(engine, &input) else {
                    panic!("not translated: {input}");
                };
                assert!(crate::db::is_readonly_allowed(&sql, engine), "{sql}");
                assert!(crate::db::dangerous_reason(&sql, engine).is_none(), "{sql}");
                assert!(
                    !crate::db::contains_multiple_statements(&sql, engine),
                    "{sql}"
                );
                assert!(
                    crate::db::agent_rejection_reason(&sql, engine).is_none(),
                    "{sql}"
                );
            }
        }
    }

    #[test]
    fn test_definition_needs_a_table() {
        for engine in [
            Engine::Postgres,
            Engine::MySql,
            Engine::Sqlite,
            Engine::DuckDb,
        ] {
            let err = translate(engine, "\\d+").unwrap_err();
            assert!(
                err.to_string().contains("\\d+ requires a table name"),
                "{err}"
            );
        }
    }

    #[test]
    fn test_definition_is_not_offered_for_sql_server() {
        let err = translate(Engine::MsSql, "\\d+ users").unwrap_err();
        assert!(
            err.to_string().contains("Unsupported meta command: \\d+"),
            "{err}"
        );
    }

    /// `\d+` has to work with the Writable switch off, on `readonly: true` connections and
    /// from the AI agent: the translated SQL must pass every statement-level guard
    /// (it is one read-only statement, never auto-limited into something invalid)
    #[test]
    fn test_definition_sql_passes_the_guards() {
        let cases = [
            (Engine::Postgres, "\\d+ public.users"),
            (Engine::MySql, "\\d+ shop.users"),
            (Engine::Sqlite, "\\d+ users"),
            (Engine::Sqlite, "\\d+ aux.users"),
            (Engine::DuckDb, "\\d+ users"),
            (Engine::DuckDb, "\\d+ main.users"),
        ];
        for (engine, input) in cases {
            let sql = sql_of(engine, input);
            assert!(crate::db::is_readonly_allowed(&sql, engine), "{sql}");
            assert!(crate::db::dangerous_reason(&sql, engine).is_none(), "{sql}");
            assert!(
                !crate::db::contains_multiple_statements(&sql, engine),
                "{sql}"
            );
            assert!(
                crate::db::agent_rejection_reason(&sql, engine).is_none(),
                "{sql}"
            );
        }
    }
}
