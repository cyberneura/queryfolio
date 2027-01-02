// Run: node --experimental-strip-types tests/leave.test.mts
import assert from "node:assert/strict";
import { saveBeforeLeaving, type LeavingTab } from "../src/lib/leave.ts";

const tab = (file: string, dirty: boolean, conflicted = false): LeavingTab => ({
  connection: "shop",
  file,
  dirty,
  conflicted,
});

// Nothing edited: nothing is written
{
  let saves = 0;
  const tabs = [tab("a.sql", false)];
  assert.deepEqual(await saveBeforeLeaving(() => tabs, async () => void saves++), []);
  assert.equal(saves, 0);
}

// Every edited tab is saved, not only the one autosave is scheduled for
{
  const saved: string[] = [];
  const tabs = [tab("a.sql", true), tab("b.sql", false), tab("c.sql", true)];
  const unsaved = await saveBeforeLeaving(
    () => tabs,
    async (t) => {
      saved.push(t.file);
      t.dirty = false;
    },
  );
  assert.deepEqual(saved, ["a.sql", "c.sql"]);
  assert.deepEqual(unsaved, []);
}

// A conflicted tab is never written, and is reported like one whose save fails
{
  const tried: string[] = [];
  const tabs = [tab("conflict.sql", true, true), tab("readonly.sql", true), tab("ok.sql", true)];
  const unsaved = await saveBeforeLeaving(
    () => tabs,
    async (t) => {
      tried.push(t.file);
      if (t.file === "ok.sql") {
        t.dirty = false;
      }
    },
  );
  assert.ok(!tried.includes("conflict.sql"));
  assert.deepEqual(unsaved, ["conflict.sql (shop)", "readonly.sql (shop)"]);
}

// Typing during the write (the save leaves the tab dirty) is saved by the next pass
{
  let saves = 0;
  const tabs = [tab("a.sql", true)];
  const unsaved = await saveBeforeLeaving(
    () => tabs,
    async (t) => {
      saves++;
      t.dirty = saves < 2;
    },
  );
  assert.equal(saves, 2);
  assert.deepEqual(unsaved, []);
}

// The save finds an external change: reported, and not tried again
{
  let saves = 0;
  const tabs = [tab("a.sql", true)];
  const unsaved = await saveBeforeLeaving(
    () => tabs,
    async (t) => {
      saves++;
      t.conflicted = true;
    },
  );
  assert.equal(saves, 1);
  assert.deepEqual(unsaved, ["a.sql (shop)"]);
}

// A tab closed while another one was written is neither saved nor reported
{
  let tabs = [tab("a.sql", true), tab("closed.sql", true)];
  const saved: string[] = [];
  const unsaved = await saveBeforeLeaving(
    () => tabs,
    async (t) => {
      saved.push(t.file);
      t.dirty = false;
      tabs = tabs.slice(0, 1);
    },
  );
  assert.deepEqual(saved, ["a.sql"]);
  assert.deepEqual(unsaved, []);
}

console.log("leave: ok");
