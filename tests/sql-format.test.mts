import { test } from "node:test";
import assert from "node:assert/strict";
import { formatSql } from "../src/lib/sqlFormat.ts";

// Expected text is written as an array of lines so the layout is readable in the test
const lines = (...l: string[]) => l.join("\n");

test("SELECT keeps the layout it had before other statements were added", () => {
  assert.equal(
    formatSql("select a, b from t where x = 1 and y between 1 and 2 or z in (1,2) order by a desc limit 10"),
    lines(
      "SELECT", "  a,", "  b", "FROM", "  t", "WHERE", "  x = 1", "  AND y BETWEEN 1 AND 2",
      "  OR z IN (1, 2)", "ORDER BY", "  a DESC", "LIMIT 10",
    ),
  );
  assert.equal(
    formatSql(
      "select distinct u.id, count(*) as n from users u left outer join orders o on o.user_id = u.id where u.name like 'a%' group by u.id having count(*) > 1 order by n desc limit 5 offset 10;",
    ),
    lines(
      "SELECT DISTINCT", "  u.id,", "  count(*) AS n", "FROM", "  users u", "  LEFT OUTER JOIN orders o",
      "  ON o.user_id = u.id", "WHERE", "  u.name LIKE 'a%'", "GROUP BY", "  u.id", "HAVING",
      "  count(*) > 1", "ORDER BY", "  n DESC", "LIMIT 5", "OFFSET 10;",
    ),
  );
  assert.equal(
    formatSql("select a from t union all select b from u"),
    lines("SELECT", "  a", "FROM", "  t", "UNION ALL", "SELECT", "  b", "FROM", "  u"),
  );
});

test("words that start a clause only in UPDATE / DELETE stay ordinary inside a SELECT", () => {
  // `returning` is not reserved everywhere: it must neither split the SELECT nor be uppercased
  assert.equal(
    formatSql("select returning, conflict from t where ignore = 1"),
    lines("SELECT", "  returning,", "  conflict", "FROM", "  t", "WHERE", "  ignore = 1"),
  );
});

test("WITH puts each CTE body on its own indented lines", () => {
  assert.equal(
    formatSql(
      "with a as (select id, name from users where active = 1), b (x, y) as materialized (select 1, 2) select a.id, b.x from a join b on b.x = a.id where a.id > 3",
    ),
    lines(
      "WITH a AS (", "  SELECT", "    id,", "    name", "  FROM", "    users", "  WHERE", "    active = 1",
      "),", "b (x, y) AS MATERIALIZED (", "  SELECT", "    1,", "    2", ")",
      "SELECT", "  a.id,", "  b.x", "FROM", "  a", "  JOIN b", "  ON b.x = a.id", "WHERE", "  a.id > 3",
    ),
  );
  assert.equal(
    formatSql("with recursive t(n) as (select 1 union all select n + 1 from t where n < 5) select n from t;"),
    lines(
      "WITH RECURSIVE t (n) AS (", "  SELECT", "    1", "  UNION ALL", "  SELECT", "    n + 1", "  FROM",
      "    t", "  WHERE", "    n < 5", ")", "SELECT", "  n", "FROM", "  t;",
    ),
  );
});

test("WITH in front of INSERT / UPDATE / DELETE formats the statement after it", () => {
  assert.equal(
    formatSql("with x as (select 1 as a) update t set a = 2 where a in (select a from x)"),
    lines(
      "WITH x AS (", "  SELECT", "    1 AS a", ")", "UPDATE", "  t", "SET", "  a = 2", "WHERE",
      "  a IN (SELECT a FROM x)",
    ),
  );
  assert.equal(
    formatSql("with x as (select 1 as a) delete from t where a in (select a from x)"),
    lines("WITH x AS (", "  SELECT", "    1 AS a", ")", "DELETE FROM", "  t", "WHERE", "  a IN (SELECT a FROM x)"),
  );
  assert.equal(
    formatSql("with x as (select 1 as a) insert into t (a) select a from x"),
    lines("WITH x AS (", "  SELECT", "    1 AS a", ")", "INSERT INTO t (", "  a", ")", "SELECT", "  a", "FROM", "  x"),
  );
});

test("a CTE body that cannot be laid out stays on one line", () => {
  // The body holds a string that spans lines: indenting it would change the string
  const multi = "with a as (select 'x\ny' as s) select s from a";
  assert.equal(
    formatSql(multi),
    lines("WITH a AS (", "  SELECT 'x", "y' AS s", ")", "SELECT", "  s", "FROM", "  a"),
  );
  // VALUES as a CTE body is not a statement this formatter knows
  assert.equal(
    formatSql("with v (a) as (values (1), (2)) select a from v"),
    lines("WITH v (a) AS (", "  VALUES (1), (2)", ")", "SELECT", "  a", "FROM", "  v"),
  );
});

test("UPDATE lists one assignment per line", () => {
  assert.equal(
    formatSql(
      "update users u set name = 'a', updated_at = now(), n = (select count(*) from o where o.u = u.id) where id = 1 and x in (1,2) returning id, name",
    ),
    lines(
      "UPDATE", "  users u", "SET", "  name = 'a',", "  updated_at = now(),",
      "  n = (SELECT count(*) FROM o WHERE o.u = u.id)", "WHERE", "  id = 1", "  AND x IN (1, 2)",
      "RETURNING", "  id,", "  name",
    ),
  );
  // MySQL: joins in the target, ORDER BY / LIMIT
  assert.equal(
    formatSql("update a join b on b.id = a.id set a.x = b.x where b.y > 1 order by a.id limit 10"),
    lines(
      "UPDATE", "  a", "  JOIN b", "  ON b.id = a.id", "SET", "  a.x = b.x", "WHERE", "  b.y > 1",
      "ORDER BY", "  a.id", "LIMIT 10",
    ),
  );
  // PostgreSQL: UPDATE ... FROM
  assert.equal(
    formatSql("update t set a = s.a from s where s.id = t.id"),
    lines("UPDATE", "  t", "SET", "  a = s.a", "FROM", "  s", "WHERE", "  s.id = t.id"),
  );
});

test("DELETE", () => {
  assert.equal(
    formatSql("delete from logs where created_at < '2020-01-01' and level = 'debug' limit 100"),
    lines("DELETE FROM", "  logs", "WHERE", "  created_at < '2020-01-01'", "  AND level = 'debug'", "LIMIT 100"),
  );
  // MySQL multi-table form keeps the table list apart from FROM
  assert.equal(
    formatSql("delete t1 from t1 join t2 on t2.id = t1.id where t2.x is null"),
    lines("DELETE", "  t1", "FROM", "  t1", "  JOIN t2", "  ON t2.id = t1.id", "WHERE", "  t2.x IS NULL"),
  );
  assert.equal(
    formatSql("delete from t using u where u.id = t.id returning t.id;"),
    lines("DELETE FROM", "  t", "  USING u", "WHERE", "  u.id = t.id", "RETURNING", "  t.id;"),
  );
});

test("INSERT ... VALUES lists columns and rows", () => {
  assert.equal(
    formatSql(
      "insert into t (a, b, c) values (1, 'x', now()), (2, 'y', null) on conflict (a) do update set b = excluded.b returning a, b",
    ),
    lines(
      "INSERT INTO t (", "  a,", "  b,", "  c", ")", "VALUES", "  (1, 'x', now()),", "  (2, 'y', NULL)",
      "ON CONFLICT (a) DO UPDATE SET b = excluded.b", "RETURNING", "  a,", "  b",
    ),
  );
  assert.equal(
    formatSql("insert into t values (1, 2) on conflict do nothing"),
    lines("INSERT INTO t", "VALUES", "  (1, 2)", "ON CONFLICT DO NOTHING"),
  );
  assert.equal(
    formatSql("insert into t (a) values (1) on duplicate key update a = values(a), b = 2"),
    lines("INSERT INTO t (", "  a", ")", "VALUES", "  (1)", "ON DUPLICATE KEY UPDATE a = values(a), b = 2"),
  );
});

test("INSERT with other sources", () => {
  assert.equal(
    formatSql("insert into t (a, b) select x, y from s join u on u.id = s.id where y > 1 order by x"),
    lines(
      "INSERT INTO t (", "  a,", "  b", ")", "SELECT", "  x,", "  y", "FROM", "  s", "  JOIN u",
      "  ON u.id = s.id", "WHERE", "  y > 1", "ORDER BY", "  x",
    ),
  );
  assert.equal(
    formatSql("insert ignore into db.t select * from s"),
    lines("INSERT IGNORE INTO db.t", "SELECT", "  *", "FROM", "  s"),
  );
  assert.equal(formatSql("insert into t default values"), lines("INSERT INTO t", "DEFAULT VALUES"));
  assert.equal(
    formatSql("insert into t set a = 1, b = 2"),
    lines("INSERT INTO t", "SET", "  a = 1,", "  b = 2"),
  );
});

test("statements outside the grammar come back untouched", () => {
  for (const sql of [
    "merge into t using s on t.id = s.id when matched then update set a = 1",
    "create table t (a int, b text)",
    "insert into t (select 1)",
    "insert t values (1)",
    "with a as (select 1) merge into t using a on true when matched then delete",
    // Line comments are not laid out (a clause moved after `--` would be commented out)
    "update t set a = 1 -- c\nwhere b = 2",
  ]) {
    assert.equal(formatSql(sql), sql, sql);
  }
});

test("quoted text is carried over byte for byte", () => {
  assert.equal(
    formatSql("update `my table` set `a b` = 'x  Y, z', c = \"Q  q\" where d = 'it''s' /* keep  This */"),
    lines(
      "UPDATE", "  `my table`", "SET", "  `a b` = 'x  Y, z',", "  c = \"Q  q\"", "WHERE", "  d = 'it''s'",
      "/* keep  This */",
    ),
  );
  assert.equal(
    formatSql("insert into s.t (a, b) values ('a,b', '(c)'), ('d)', ') values (') returning a"),
    lines(
      "INSERT INTO s.t (", "  a,", "  b", ")", "VALUES", "  ('a,b', '(c)'),", "  ('d)', ') values (')",
      "RETURNING", "  a",
    ),
  );
  assert.equal(
    formatSql("delete from t where a = 'on conflict' and b = 'returning'"),
    lines("DELETE FROM", "  t", "WHERE", "  a = 'on conflict'", "  AND b = 'returning'"),
  );
});

// A write statement must not be pointed at another table or column. Names are case-sensitive on
// some servers (MySQL table names on Linux, SQL Server with a case-sensitive collation), so a word
// is uppercased only where the grammar makes it a keyword.
test("names that look like keywords keep their case", () => {
  assert.equal(
    formatSql("delete from app.update where id = 1"),
    lines("DELETE FROM", "  app.update", "WHERE", "  id = 1"),
  );
  assert.equal(
    formatSql("select id, set, into from app.update"),
    lines("SELECT", "  id,", "  set,", "  into", "FROM", "  app.update"),
  );
  // A reserved word after a dot is a name (MySQL allows it unquoted)
  assert.equal(
    formatSql("delete from app.order where id = 1"),
    lines("DELETE FROM", "  app.order", "WHERE", "  id = 1"),
  );
  assert.equal(
    formatSql("update app.group g set g.order = 1 where g.select = 2"),
    lines("UPDATE", "  app.group g", "SET", "  g.order = 1", "WHERE", "  g.select = 2"),
  );
  assert.equal(
    formatSql("insert into app.order (a) select t.from from app.join t where t.where in (1,2)"),
    lines("INSERT INTO app.order (", "  a", ")", "SELECT", "  t.from", "FROM", "  app.join t", "WHERE", "  t.where IN (1, 2)"),
  );
  // Where a table is named, a word is a name even unqualified (ILIKE is a keyword only in PostgreSQL)
  assert.equal(formatSql("delete from ilike where id = 1"), lines("DELETE FROM", "  ilike", "WHERE", "  id = 1"));
  assert.equal(formatSql("update like set a = 1"), lines("UPDATE", "  like", "SET", "  a = 1"));
  assert.equal(formatSql("insert into between values (1)"), lines("INSERT INTO between", "VALUES", "  (1)"));
  assert.equal(
    formatSql("select a from t, ilike x, in join exists on true"),
    lines("SELECT", "  a", "FROM", "  t,", "  ilike x,", "  in", "  JOIN exists", "  ON TRUE"),
  );
  // ... while the words that legitimately follow INTO / UPDATE / FROM are still keywords
  assert.equal(
    formatSql("insert into t select a from only s where a is not null"),
    lines("INSERT INTO t", "SELECT", "  a", "FROM", "  only s", "WHERE", "  a IS NOT NULL"),
  );
  // a qualified function call keeps its parenthesis attached
  assert.equal(
    formatSql("select app.values(1), s.in(2) from t"),
    lines("SELECT", "  app.values(1),", "  s.in(2)", "FROM", "  t"),
  );
  // `returning` as a table, an alias, a column: not the clause
  assert.equal(
    formatSql("update returning set id = 1 where id = 2"),
    lines("UPDATE", "  returning", "SET", "  id = 1", "WHERE", "  id = 2"),
  );
  assert.equal(
    formatSql("delete from t returning where returning.id = 1"),
    lines("DELETE FROM", "  t returning", "WHERE", "  returning.id = 1"),
  );
  assert.equal(
    formatSql("insert into dst select id from returning"),
    lines("INSERT INTO dst", "SELECT", "  id", "FROM", "  returning"),
  );
  assert.equal(
    formatSql("update t set returning = 1, values = 2"),
    lines("UPDATE", "  t", "SET", "  returning = 1,", "  values = 2"),
  );
  // and the clause itself still is one
  assert.equal(
    formatSql("delete from t where a is null returning *"),
    lines("DELETE FROM", "  t", "WHERE", "  a IS NULL", "RETURNING", "  *"),
  );
});

// Text the tokenizer does not model: moving whitespace there would change the statement, and the
// token comparison cannot notice (it reads both sides the same wrong way).
test("aliases keep their case where they are declared and where they are used", () => {
  assert.equal(
    formatSql("update users as ilike set ilike.x = 1 where ilike.id = 2"),
    lines("UPDATE", "  users AS ilike", "SET", "  ilike.x = 1", "WHERE", "  ilike.id = 2"),
  );
  assert.equal(
    formatSql("update users ilike set ilike.x = 1 where ilike.id = 2"),
    lines("UPDATE", "  users ilike", "SET", "  ilike.x = 1", "WHERE", "  ilike.id = 2"),
  );
  assert.match(formatSql("select ilike.x from users as ilike where ilike.x like 'a'"), /users AS ilike/);
});

test("text that cannot be laid out safely comes back untouched", () => {
  for (const sql of [
    // SQLite bracket identifier in a write: `[a - b]` would be another column
    "update t set [a-b] = 7",
    // Backslash before the closing quote: an escape in MySQL, not in SQLite / PostgreSQL
    "update t set v = 'a\\' -- '\n|| 'b' where n = 1",
    "select 'a\\' as x from t",
    // Dollar-quoted strings
    "update t set payload = $$one  two$$",
    "select $tag$a  b$tag$ from t",
    // Tokens that must stay adjacent
    "update t set a = 1 where state = :state",
    "select * from t where id = :id",
    "update t set n += 1 where id = 2",
    // @local / @@global variables and operators the tokenizer does not know
    "update t set session_id = @@SPID where id = 1",
    "update t set a = @v where id = @id",
    "select a from t where tags @> b",
    "select a from t order by p <-> q",
    "select a from t where x && y",
    "select a from t where name !~ 'x'",
    "select X'4142' from t",
    "insert into t values (0b101)",
    "insert into t values (U&'d!0061ta' UESCAPE '!')",
    'select U&"d!0061ta" from t',
    "select 1e from t",
    // PostgreSQL joins literals across a newline; on one line it is a syntax error
    "insert into t(v) values ('a'\n'b')",
    "select E'a\\n' from t",
    // Unfinished statements
    "update t set x = (1",
    "select a from t where b in (1",
    "select a from t)",
    "update t where id = 1",
    "delete where id = 1",
    "update t set a = 1 set b = 2",
  ]) {
    assert.equal(formatSql(sql), sql, sql);
  }
  // A cast is not a parameter, and brackets in a SELECT (array subscripts) do not stop formatting
  assert.equal(
    formatSql("select x::text, y := 1 from t"),
    lines("SELECT", "  x::text,", "  y := 1", "FROM", "  t"),
  );
  assert.notEqual(formatSql("select arr[1] from t"), "select arr[1] from t");
  // a sign after an operator is two tokens anyway (the space after it is how SELECT was always rendered)
  assert.equal(
    formatSql("select a from t where x=-1 and y>=+2 and f(-1,-2) > (-3)"),
    lines("SELECT", "  a", "FROM", "  t", "WHERE", "  x = - 1", "  AND y >= + 2", "  AND f(- 1, - 2) > (- 3)"),
  );
  // T-SQL brackets are lexed as identifiers, so they are fine in a write
  assert.equal(
    formatSql("update t set [a-b] = 7", "mssql"),
    lines("UPDATE", "  t", "SET", "  [a-b] = 7"),
  );
});

test("SQL Server identifiers and strings survive UPDATE / DELETE / INSERT", () => {
  assert.equal(
    formatSql("update [my table] set [a]]b] = N'x' where [select] = 1", "mssql"),
    lines("UPDATE", "  [my table]", "SET", "  [a]]b] = N'x'", "WHERE", "  [select] = 1"),
  );
  assert.equal(
    formatSql("insert into #tmp ([order id]) values (1)", "mssql"),
    lines("INSERT INTO #tmp (", "  [order id]", ")", "VALUES", "  (1)"),
  );
});

test("SQL Server write statements keep words that are identifiers there", () => {
  // ILIKE / LIMIT / OFFSET / USING / TRUE are not reserved in T-SQL; with a case-sensitive
  // collation ILIKE would be another column
  assert.equal(
    formatSql("update dbo.t set ilike = 1, limit = 2 where offset = 3 and using is null", "mssql"),
    lines("UPDATE", "  dbo.t", "SET", "  ilike = 1,", "  limit = 2", "WHERE", "  offset = 3", "  AND using IS NULL"),
  );
  assert.equal(
    formatSql("insert into t (ilike, true) values (1, 2)", "mssql"),
    lines("INSERT INTO t (", "  ilike,", "  true", ")", "VALUES", "  (1, 2)"),
  );
  assert.equal(
    formatSql("delete from t where ilike = 1 or returning = 2", "mssql"),
    lines("DELETE FROM", "  t", "WHERE", "  ilike = 1", "  OR returning = 2"),
  );
  // a SELECT is laid out as before
  assert.match(formatSql("select a from t where b like 'x' order by a", "mssql"), /ORDER BY/);
});

test("prefixed placeholders the tokenizer splits are left alone", () => {
  // SQLite `?1` would come out as `? 1`
  const numbered = "insert into t(x) values (?1)";
  assert.equal(formatSql(numbered), numbered);
  const temp = "delete from #tmp where id = 1";
  assert.equal(formatSql(temp), temp);
  // a bare `?` and `$1` (one word) are still laid out
  assert.equal(
    formatSql("insert into t(x) values (?, ?)"),
    lines("INSERT INTO t (", "  x", ")", "VALUES", "  (?, ?)"),
  );
  assert.match(formatSql("update t set a = $1 where id = $2"), /a = \$1/);
});

test("an operator that ends in a sign is not split", () => {
  // PostgreSQL `?-` (is horizontal) would come out as `? - seg`
  const horizontal = "update t set horizontal = ?- seg where id = 1";
  assert.equal(formatSql(horizontal), horizontal);
  // a sign after a comparison or arithmetic operator is still two tokens
  assert.match(formatSql("update t set a=-1 where b>=-2 and c = d*-1"), /^UPDATE\n {2}t\nSET\n/);
});

test("formatting the output again gives the same text", () => {
  for (const sql of [
    "with a as (select 1 as x) select x from a",
    "update t set a = 1, b = 2 where c = 3 returning a",
    "delete from t where a = 1",
    "insert into t (a, b) values (1, 2), (3, 4) on conflict (a) do nothing returning a",
    "insert into t (a) select a from s",
  ]) {
    const once = formatSql(sql);
    assert.equal(formatSql(once), once, sql);
  }
});
