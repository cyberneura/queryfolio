import { test } from "node:test";
import assert from "node:assert/strict";
import type { ProcessInfo } from "../src/lib/api.ts";
import { blockedByLabel, blockerText, blockingMap, visibleProcesses } from "../src/lib/processBlocking.ts";

function proc(id: string, over: Partial<ProcessInfo> = {}): ProcessInfo {
  return {
    id,
    user: "app",
    host: null,
    db: null,
    command: "Query",
    time_secs: 1,
    state: null,
    info: null,
    idle: false,
    blocked_by: [],
    fields: [],
    ...over,
  };
}

test("blockingMap turns blocked_by around", () => {
  const list = [
    proc("101", { idle: true }),
    proc("205", { blocked_by: ["101"] }),
    proc("311", { blocked_by: ["101", "205"] }),
    proc("400"),
  ];
  const map = blockingMap(list);
  assert.deepEqual(map.get("101"), ["205", "311"]);
  assert.deepEqual(map.get("205"), ["311"]);
  assert.equal(map.has("311"), false);
  assert.equal(map.has("400"), false);
});

test("blockingMap keeps blockers that are not listed and tolerates a missing field", () => {
  // The session that fetched the list is left out of it, and an older backend has no blocked_by
  const old = proc("1") as Partial<ProcessInfo>;
  delete old.blocked_by;
  const map = blockingMap([old as ProcessInfo, proc("2", { blocked_by: ["999", "999"] })]);
  assert.deepEqual(map.get("999"), ["2"]);
  assert.equal(map.size, 1);
});

test("idle sessions that block someone stay visible", () => {
  const list = [
    proc("101", { idle: true }),
    proc("102", { idle: true }),
    proc("205", { blocked_by: ["101"] }),
  ];
  const map = blockingMap(list);
  assert.deepEqual(visibleProcesses(list, false, map).map((p) => p.id), ["101", "205"]);
  assert.deepEqual(visibleProcesses(list, true, map).map((p) => p.id), ["101", "102", "205"]);
  assert.deepEqual(visibleProcesses(list, false, new Map()).map((p) => p.id), ["205"]);
});

test("blockedByLabel keeps the row badge short", () => {
  assert.equal(blockedByLabel(proc("1")), null);
  assert.equal(blockedByLabel(proc("1", { blocked_by: ["101"] })), "blocked by #101");
  assert.equal(blockedByLabel(proc("1", { blocked_by: ["101", "311", "7"] })), "blocked by #101 +2");
  // PostgreSQL: a prepared transaction has no session
  assert.equal(blockedByLabel(proc("1", { blocked_by: ["0"] })), "blocked by prepared transaction");
  assert.equal(blockerText("0"), "prepared transaction");
  assert.equal(blockerText("12"), "#12");
});
