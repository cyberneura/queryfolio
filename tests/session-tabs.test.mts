import assert from "node:assert/strict";
import { test } from "node:test";
import {
  MAX_SESSION_TABS,
  buildSession,
  parseSession,
  pickActive,
  planRestore,
  restoreEnabled,
} from "../src/lib/sessionTabs.ts";

const tabs = [
  { id: 1, connection: "prod", file: "a.sql" },
  { id: 2, connection: "prod", file: "b.sql" },
  { id: 5, connection: "dev", file: "a.sql" },
];

test("restoring is on unless turned off", () => {
  assert.equal(restoreEnabled(null), true);
  assert.equal(restoreEnabled(undefined), true);
  assert.equal(restoreEnabled("1"), true);
  assert.equal(restoreEnabled("0"), false);
});

test("a session keeps names, order and the active tabs only", () => {
  const session = buildSession(
    tabs,
    new Map([
      ["prod", 1],
      ["dev", 5],
    ]),
    5,
  );
  assert.deepEqual(session, {
    version: 1,
    tabs: [
      { connection: "prod", file: "a.sql" },
      { connection: "prod", file: "b.sql" },
      { connection: "dev", file: "a.sql" },
    ],
    activeByConnection: [
      { connection: "prod", file: "a.sql" },
      { connection: "dev", file: "a.sql" },
    ],
    active: { connection: "dev", file: "a.sql" },
  });
  // round trip
  assert.deepEqual(parseSession(JSON.stringify(session)), session);
});

test("stale ids in the active maps are left out", () => {
  const session = buildSession(
    tabs,
    new Map([
      ["prod", 99], // closed tab
      ["dev", 1], // a tab of another connection
    ]),
    42,
  );
  assert.deepEqual(session.activeByConnection, []);
  assert.equal(session.active, null);
  assert.deepEqual(buildSession([], new Map(), null).tabs, []);
});

test("anything that is not a saved session restores nothing", () => {
  for (const raw of [null, undefined, "", "not json", "[]", "3", '{"version":2,"tabs":[]}', '{"version":1}']) {
    assert.equal(parseSession(raw), null, String(raw));
  }
});

test("malformed entries and duplicates are dropped, the rest is kept", () => {
  const session = parseSession(
    JSON.stringify({
      version: 1,
      tabs: [
        { connection: "prod", file: "a.sql" },
        { connection: "prod", file: "a.sql" },
        { connection: "", file: "x.sql" },
        { connection: "prod" },
        "junk",
        null,
        { connection: "dev", file: 3 },
        { connection: "dev", file: "b.sql" },
      ],
      activeByConnection: [
        { connection: "prod", file: "a.sql" },
        { connection: "prod", file: "b.sql" },
        { connection: "dev", file: 7 },
        "junk",
      ],
      active: { connection: "prod" },
    }),
  );
  assert.deepEqual(session, {
    version: 1,
    tabs: [
      { connection: "prod", file: "a.sql" },
      { connection: "dev", file: "b.sql" },
    ],
    activeByConnection: [{ connection: "prod", file: "a.sql" }],
    active: null,
  });
  // the format of an object keyed by connection name is not read
  assert.deepEqual(
    parseSession('{"version":1,"tabs":[],"activeByConnection":{"prod":"a.sql"},"active":null}')
      ?.activeByConnection,
    [],
  );
});

test("a connection named __proto__ keeps its active tab", () => {
  const session = buildSession(
    [{ id: 1, connection: "__proto__", file: "a.sql" }],
    new Map([["__proto__", 1]]),
    1,
  );
  const back = parseSession(JSON.stringify(session));
  assert.deepEqual(back?.activeByConnection, [{ connection: "__proto__", file: "a.sql" }]);
});

test("the number of tabs is capped on both sides", () => {
  const many = Array.from({ length: MAX_SESSION_TABS + 50 }, (_, i) => ({
    id: i,
    connection: "prod",
    file: `q${i}.sql`,
  }));
  assert.equal(buildSession(many, new Map(), null).tabs.length, MAX_SESSION_TABS);
  const raw = JSON.stringify({
    version: 1,
    tabs: many.map(({ connection, file }) => ({ connection, file })),
    activeByConnection: [],
    active: null,
  });
  assert.equal(parseSession(raw)?.tabs.length, MAX_SESSION_TABS);
  // the active tab is kept even when it is beyond the cap
  const last = many[many.length - 1];
  const capped = buildSession(many, new Map(), last.id);
  assert.equal(capped.tabs.length, MAX_SESSION_TABS);
  assert.deepEqual(capped.active, { connection: "prod", file: last.file });
  assert.deepEqual(capped.tabs[MAX_SESSION_TABS - 1], capped.active);
});

test("tabs of a connection that left the config are skipped", () => {
  const session = buildSession(tabs, new Map(), 1);
  assert.deepEqual(planRestore(session, ["prod", "other"]), {
    tabs: [
      { connection: "prod", file: "a.sql" },
      { connection: "prod", file: "b.sql" },
    ],
    skipped: 1,
  });
  assert.deepEqual(planRestore(session, []), { tabs: [], skipped: 3 });
});

test("the active tab falls back when it could not be reopened", () => {
  const session = buildSession(tabs, new Map(), 2); // prod / b.sql
  const all = session.tabs;
  assert.deepEqual(pickActive(session, all), { connection: "prod", file: "b.sql" });
  // b.sql is gone: the last reopened tab of the same connection
  assert.deepEqual(pickActive(session, [all[0], all[2]]), { connection: "prod", file: "a.sql" });
  // the whole connection is gone: the last reopened tab
  assert.deepEqual(pickActive(session, [all[2]]), { connection: "dev", file: "a.sql" });
  assert.equal(pickActive(session, []), null);
  // nothing was active
  assert.deepEqual(pickActive({ ...session, active: null }, all), { connection: "dev", file: "a.sql" });
});
