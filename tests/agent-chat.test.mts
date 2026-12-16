import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  chatPrompt,
  MAX_STATEMENT_CHARS,
  oncePrompt,
  schemaSummary,
  skillBody,
} from "../src/lib/agentChat/context.ts";
import type { AgentEditorContext } from "../src/lib/agentChat/context.ts";
import { canDispatch, createQueued, mergeUp, takeNext } from "../src/lib/agentChat/queue.ts";

const context: AgentEditorContext = {
  connection: "reporting",
  engine: "postgres",
  database: "app",
  filePath: "/home/me/.config/queryfolio/sqlfiles/reporting/monthly.sql",
  statement: "SELECT * FROM users",
};

test("the chat prompt carries the connection, the open file and the statement", () => {
  const prompt = chatPrompt("Add a WHERE clause", context);
  assert.ok(prompt.startsWith("<queryfolio-context>"));
  assert.ok(prompt.includes("Connection: reporting (postgres), database: app"));
  assert.ok(prompt.includes(`Query file open in the editor: ${context.filePath}`));
  assert.ok(prompt.includes("```sql\nSELECT * FROM users\n```"));
  // The request comes last, after the closing tag
  assert.ok(prompt.endsWith("</queryfolio-context>\n\nAdd a WHERE clause"));
});

test("without a context the request is sent as is", () => {
  assert.equal(chatPrompt("hello", null), "hello");
});

test("missing parts are left out or said plainly", () => {
  const prompt = chatPrompt("hi", { ...context, database: null, filePath: null, statement: "  " });
  assert.ok(prompt.includes("Connection: reporting (postgres)\n"));
  assert.ok(prompt.includes("No query file is open in the editor."));
  assert.ok(!prompt.includes("Statement at the cursor"));
});

test("a statement cannot close its code fence and is clipped", () => {
  const tricky = chatPrompt("x", { ...context, statement: "SELECT '```'; ````" });
  assert.ok(tricky.includes("`````sql\nSELECT '```'; ````\n`````"));
  const long = chatPrompt("x", { ...context, statement: "a".repeat(MAX_STATEMENT_CHARS + 50) });
  assert.ok(long.includes(`${"a".repeat(MAX_STATEMENT_CHARS)}\n… (truncated)`));
  assert.ok(!long.includes("a".repeat(MAX_STATEMENT_CHARS + 1)));
});

test("the schema summary fits its budget and counts what it left out", () => {
  assert.equal(schemaSummary(null), "");
  assert.equal(schemaSummary({}), "");
  const map = { users: ["id", "name"], orders: ["id", "user_id"], big: ["x".repeat(100)] };
  assert.equal(schemaSummary(map), `users(id, name)\norders(id, user_id)\nbig(${"x".repeat(100)})`);
  assert.equal(schemaSummary(map, 40), "users(id, name)\norders(id, user_id)\n… and 1 more tables");
  // The schema goes into the prompt only when given (first message of a conversation)
  assert.ok(!chatPrompt("x", context).includes("Tables (name(columns))"));
  assert.ok(chatPrompt("x", context, { schema: schemaSummary(map) }).includes("Tables (name(columns)):\nusers(id, name)"));
});

test("the one-shot prompt asks for an edit of the open file and a short reply", () => {
  const prompt = oncePrompt("  sort by created_at  ", context);
  assert.ok(prompt.includes(`Query file open in the editor: ${context.filePath}`));
  assert.ok(prompt.includes("Do not run anything."));
  assert.ok(prompt.endsWith("Instruction:\nsort by created_at"));
  // It never starts with a dash (it is passed as a command-line argument)
  assert.ok(/^[A-Za-z]/.test(prompt));
});

test("queued messages are sent in order, merged upward, and dropped when emptied", () => {
  const queue = [createQueued("one"), createQueued("  "), createQueued("two"), createQueued("three")];
  assert.equal(mergeUp(queue, 3), true);
  assert.equal(mergeUp(queue, 0), false);
  assert.equal(takeNext(queue), "one");
  assert.equal(takeNext(queue), "two\n\nthree");
  assert.equal(takeNext(queue), null);
  const state = { queued: 1, held: false, busy: false, ready: true, running: true, starting: false };
  assert.equal(canDispatch(state), true);
  assert.equal(canDispatch({ ...state, held: true }), false);
  assert.equal(canDispatch({ ...state, busy: true }), false);
});

test("unsaved editor changes are pointed out to the agent", () => {
  assert.ok(
    chatPrompt("x", { ...context, unsaved: true }).includes(
      "Warning: the editor has changes that could not be saved; the file on disk is older.",
    ),
  );
  assert.ok(!chatPrompt("x", { ...context, unsaved: false }).includes("Warning:"));
  // Without an open file there is nothing to warn about
  assert.ok(!chatPrompt("x", { ...context, filePath: null, unsaved: true }).includes("Warning:"));
});

const skill = skillBody(
  readFileSync(new URL("../skills/queryfolio/SKILL.md", import.meta.url), "utf8"),
);

test("the shipped skill is sent whole, without its frontmatter", () => {
  assert.ok(skill.startsWith("# Queryfolio\n") || skill.startsWith("# Queryfolio\r\n"));
  assert.ok(skill.includes("\n## Run and Log"));
  assert.ok(skill.endsWith("[references/files-and-cli.md](references/files-and-cli.md)."));
  // CRLF checkouts (Windows) and a file without frontmatter
  assert.equal(skillBody("---\r\nname: x\r\n---\r\n\r\n# T\r\n\r\n---\r\nend"), "# T\r\n\r\n---\r\nend");
  assert.equal(skillBody("# T\n\n---\n\nx\n\n---\n"), "# T\n\n---\n\nx\n\n---");
});

test("the skill goes in front of the context and the request stays last", () => {
  const prompt = chatPrompt("hi", context, { schema: "users(id)", skill });
  assert.ok(prompt.startsWith("<queryfolio-skill>"));
  assert.ok(prompt.includes(skill));
  assert.ok(prompt.indexOf("</queryfolio-skill>") < prompt.indexOf("<queryfolio-context>"));
  assert.ok(prompt.endsWith("</queryfolio-context>\n\nhi"));
  // A first message without an editor context still introduces the app
  const bare = chatPrompt("hi", null, { skill });
  assert.ok(bare.includes(skill));
  assert.ok(bare.endsWith("</queryfolio-skill>\n\nhi"));
  assert.ok(!chatPrompt("hi", context).includes("<queryfolio-skill>"));
});

test("the Run and Log rule needs an SQL connection but no editor context", () => {
  assert.ok(chatPrompt("x", context, { runLog: true }).includes("`-- 📝 <short label>`"));
  // A queued message sent after the user switched to another connection
  const queued = chatPrompt("x", null, { runLog: true });
  assert.ok(queued.includes("`-- 📝 <short label>`"));
  assert.ok(!queued.includes("Connection:"));
  assert.ok(queued.endsWith("</queryfolio-context>\n\nx"));
  // Redis and Elasticsearch editors have no Run and Log
  assert.ok(!chatPrompt("x", context, { runLog: false }).includes("📝"));
});

test("the agent is told where the reference files of the skill are", () => {
  const dir = "/home/me/.config/queryfolio/skill";
  const first = chatPrompt("x", context, { skill, skillDir: dir });
  assert.ok(first.includes(`The files it links to are below ${dir}\n`));
  // Later messages carry the path again, also without an editor context
  assert.ok(chatPrompt("x", context, { skillDir: dir }).includes(`${dir}/SKILL.md`));
  assert.ok(chatPrompt("x", null, { skillDir: dir }).includes(`${dir}/SKILL.md`));
  // They could not be written: the copy on GitHub
  assert.ok(chatPrompt("x", context, { skill }).includes("below https://github.com/cyberneura/queryfolio/"));
});
