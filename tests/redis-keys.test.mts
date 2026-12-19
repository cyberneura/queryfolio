import assert from "node:assert/strict";
import { test } from "node:test";
import { formatTtl, mergeKeyPage, readCommandFor, scanPattern } from "../src/lib/redisKeys.ts";

const key = (k: string, type = "string", ttl: number | null = null, arg = k) => ({
  key: k,
  arg,
  type,
  ttl,
});

test("readCommandFor builds a read command for each type", () => {
  assert.equal(readCommandFor("string", "user:1"), "GET user:1");
  assert.equal(readCommandFor("hash", "h"), "HGETALL h");
  assert.equal(readCommandFor("list", "l"), "LRANGE l 0 99");
  assert.equal(readCommandFor("set", "s"), "SMEMBERS s");
  assert.equal(readCommandFor("zset", "z"), "ZRANGE z 0 99 WITHSCORES");
  assert.equal(readCommandFor("stream", "x"), "XRANGE x - + COUNT 100");
  // A quoted key is embedded unchanged
  assert.equal(readCommandFor("string", '"a b"'), 'GET "a b"');
  // Unknown (module) types fall back to TYPE
  assert.equal(readCommandFor("ReJSON-RL", "j"), "TYPE j");
});

test("formatTtl shortens to the largest unit", () => {
  assert.equal(formatTtl(null), "");
  assert.equal(formatTtl(0), "0s");
  assert.equal(formatTtl(59), "59s");
  assert.equal(formatTtl(60), "1m");
  assert.equal(formatTtl(3599), "59m");
  assert.equal(formatTtl(3600), "1h");
  assert.equal(formatTtl(86399), "23h");
  assert.equal(formatTtl(86400 * 3 + 5), "3d");
});

test("mergeKeyPage de-duplicates by argument, newer wins, sorted by key", () => {
  const shown = [key("b"), key("a", "string", 10)];
  const merged = mergeKeyPage(shown, [key("a", "hash", null), key("c")]);
  assert.deepEqual(
    merged.map((k) => [k.key, k.type, k.ttl]),
    [
      ["a", "hash", null],
      ["b", "string", null],
      ["c", "string", null],
    ],
  );
  // Two binary keys that display the same (U+FFFD) stay apart: they differ in arg
  const bin = mergeKeyPage([], [key("�", "string", null, '"\\xff"'), key("�", "string", null, '"\\xfe"')]);
  assert.equal(bin.length, 2);
});

test("scanPattern defaults to * and keeps spaces", () => {
  assert.equal(scanPattern(""), "*");
  assert.equal(scanPattern("user:*"), "user:*");
  assert.equal(scanPattern("user:* "), "user:* ");
});
