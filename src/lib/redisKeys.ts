/// Helpers of the Redis KEYS pane (CYBERNEURA-DEV-1587). Pure functions, tested in
/// tests/redis-keys.test.mts.

import type { RedisKeyInfo } from "./api";

/// How many items the inserted read commands ask for (LRANGE / ZRANGE / XRANGE)
export const READ_COMMAND_COUNT = 100;

/// The read command inserted when a key is clicked. `arg` is the key already written as one
/// argument of an editor line (quoted by the backend's `quote_arg`), so it is embedded as is.
/// A type without a read command of its own (module types such as ReJSON-RL) gets `TYPE`,
/// which still runs with Writable off.
export function readCommandFor(type: string, arg: string): string {
  const last = READ_COMMAND_COUNT - 1;
  switch (type) {
    case "string":
      return `GET ${arg}`;
    case "hash":
      return `HGETALL ${arg}`;
    case "list":
      return `LRANGE ${arg} 0 ${last}`;
    case "set":
      return `SMEMBERS ${arg}`;
    case "zset":
      return `ZRANGE ${arg} 0 ${last} WITHSCORES`;
    case "stream":
      return `XRANGE ${arg} - + COUNT ${READ_COMMAND_COUNT}`;
    default:
      return `TYPE ${arg}`;
  }
}

/// A short TTL for the row: 45s / 12m / 5h / 3d (rounded down). null (no expiry) gives "".
export function formatTtl(seconds: number | null): string {
  if (seconds === null || seconds < 0) {
    return "";
  }
  if (seconds < 60) {
    return `${seconds}s`;
  }
  if (seconds < 3600) {
    return `${Math.floor(seconds / 60)}m`;
  }
  if (seconds < 86400) {
    return `${Math.floor(seconds / 3600)}h`;
  }
  return `${Math.floor(seconds / 86400)}d`;
}

/// Adds a page to the keys already shown. SCAN can return a key again on a later page (and a
/// key's type or TTL may have changed), so the newer entry replaces the older one. Sorted by
/// key: SCAN's own order is the hash table's and means nothing to the reader.
export function mergeKeyPage(shown: RedisKeyInfo[], page: RedisKeyInfo[]): RedisKeyInfo[] {
  const byArg = new Map<string, RedisKeyInfo>();
  for (const k of shown) {
    byArg.set(k.arg, k);
  }
  for (const k of page) {
    byArg.set(k.arg, k);
  }
  return [...byArg.values()].sort((a, b) =>
    a.key < b.key ? -1 : a.key > b.key ? 1 : a.arg < b.arg ? -1 : a.arg > b.arg ? 1 : 0,
  );
}

/// The pattern sent to SCAN MATCH: the input as typed, or `*` when it is empty. Spaces are kept:
/// they are part of a MATCH pattern (a key can end with one).
export function scanPattern(input: string): string {
  return input === "" ? "*" : input;
}
