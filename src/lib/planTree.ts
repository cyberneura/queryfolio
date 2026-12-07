/**
 * Execution plan tree for EXPLAIN results (CYBERNEURA-DEV-1479).
 *
 * The Explain button produces a JSON plan on PostgreSQL (`EXPLAIN (ANALYZE, BUFFERS, FORMAT
 * JSON)`) and MySQL (`EXPLAIN FORMAT=JSON`). The result tab shows that JSON as one cell, which
 * is unreadable, so these pure functions turn it into a tree of nodes the results pane can
 * render with folding, plus an indented text for the AI's Analyze.
 *
 * Detection is by shape (the caller only asks for EXPLAIN tabs): a PostgreSQL plan is an array
 * of one element whose `Plan` has a `Node Type`; a MySQL plan is an object with `query_block`
 * holding a `select_id` (JSON format version 1, the default up to 9.4) or an object with an
 * `operation` string and a `query` (version 2, the default from 9.5). Anything else (a text
 * plan, SQLite / DuckDB / SQL Server rows, a hand-typed EXPLAIN without FORMAT JSON, several
 * PostgreSQL plans from a rule rewrite) yields null and the tab keeps the plain table.
 *
 * Nothing here talks to the database: the plan is only re-shaped for display.
 */

import type { QueryResult } from "./api";

/// One "label: value" pair shown next to a node.
export interface PlanDetail {
  label: string;
  value: string;
}

export interface PlanNode {
  /// Unique within one tree (path of child indexes, e.g. "0.1.0"), used as the fold key.
  id: string;
  /// Operation, e.g. "Index Scan on orders o using orders_pkey" / "table orders (ref)".
  title: string;
  details: PlanDetail[];
  children: PlanNode[];
  /// Estimated and actual row counts differ by MISESTIMATE_RATIO or more (PostgreSQL ANALYZE only).
  misestimated: boolean;
  /// The heaviest node of the tree: the largest self time on PostgreSQL ANALYZE, the largest
  /// own cost (read + eval) on MySQL. At most one node per tree.
  heaviest: boolean;
}

export interface PlanTree {
  engine: "postgres" | "mysql";
  root: PlanNode;
  /// Plan-wide figures (PostgreSQL: planning / execution time; MySQL: query cost).
  summary: PlanDetail[];
}

/// Estimate and actual rows that differ by this factor (in either direction) are flagged.
export const MISESTIMATE_RATIO = 10;

/// A plan nested deeper than this is cut (a real plan never comes close; this only keeps a
/// hostile or broken JSON from blowing the stack of the recursive walk).
const MAX_DEPTH = 200;

/// A plan with more nodes than this is not drawn as a tree (the tab keeps the table): every
/// node is in the DOM at once, so a huge plan would make the results pane sluggish.
export const MAX_NODES = 3000;

/// Thrown by the walks when the plan has more than MAX_NODES nodes.
class TooManyNodes extends Error {}

/// Counts nodes during one walk and stops it past MAX_NODES.
const nodeCounter = () => {
  let count = 0;
  return () => {
    count += 1;
    if (count > MAX_NODES) {
      throw new TooManyNodes();
    }
  };
};

const str = (v: unknown): string | null => (typeof v === "string" ? v : null);

type Json = Record<string, unknown>;

const isObject = (v: unknown): v is Json =>
  typeof v === "object" && v !== null && !Array.isArray(v);

const num = (v: unknown): number | null =>
  typeof v === "number" && Number.isFinite(v)
    ? v
    : typeof v === "string" && v.trim() !== "" && Number.isFinite(Number(v))
      ? Number(v)
      : null;

/// Formats a number for display: integers as is (with separators), others with 3 significant decimals.
export const formatNumber = (v: number): string =>
  Number.isInteger(v)
    ? v.toLocaleString("en-US")
    : v.toLocaleString("en-US", { maximumFractionDigits: 3 });

const formatMs = (v: number): string => `${formatNumber(v)} ms`;

/// Reads the JSON plan out of a result (the single cell of the first row). The cell may come
/// as parsed JSON or as a string, depending on the column type the driver reports.
const planCell = (result: Pick<QueryResult, "rows">): unknown => {
  const cell = result.rows[0]?.[0];
  if (typeof cell !== "string") {
    return cell;
  }
  const text = cell.trim();
  if (!text.startsWith("{") && !text.startsWith("[")) {
    return null;
  }
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
};

/// Builds the plan tree of an EXPLAIN result, or null when the result is not a JSON plan.
export const parsePlanTree = (
  result: Pick<QueryResult, "columns" | "rows"> | null,
): PlanTree | null => {
  if (!result || result.columns.length !== 1 || result.rows.length !== 1) {
    return null;
  }
  const plan = planCell(result);
  try {
    if (
      Array.isArray(plan) &&
      plan.length === 1 &&
      isObject(plan[0]) &&
      isObject(plan[0].Plan) &&
      typeof plan[0].Plan["Node Type"] === "string"
    ) {
      return postgresTree(plan[0]);
    }
    if (isObject(plan) && isObject(plan.query_block) && plan.query_block.select_id !== undefined) {
      return mysqlTree(plan.query_block);
    }
    if (isObject(plan) && typeof plan.operation === "string" && typeof plan.query === "string") {
      return mysqlV2Tree(plan);
    }
  } catch (e) {
    if (e instanceof TooManyNodes) {
      return null;
    }
    throw e;
  }
  return null;
};

// ---------------------------------------------------------------------------
// PostgreSQL

/// Time spent in a node over all its loops (Actual Total Time is per loop). Under a Gather the
/// loops are counted per process (leader + workers) running side by side, so the sum over the
/// loops is divided by the number of processes (`parallel`) to stay comparable with the wall
/// clock of the rest of the plan. That is an approximation (the processes do not share the work
/// evenly), which is why the self times inside a parallel part are only a guide.
const pgTotalTime = (plan: Json, parallel = 1): number | null => {
  const time = num(plan["Actual Total Time"]);
  if (time === null) {
    return null;
  }
  return (time * (num(plan["Actual Loops"]) ?? 1)) / parallel;
};

/// Node types whose actual row count says nothing about the estimate: bitmap AND / OR nodes
/// always report 0 rows (the PostgreSQL docs say so).
const PG_NO_ROW_COUNT = new Set(["BitmapAnd", "BitmapOr"]);

/// Whether a node reads its whole input before returning a row. Below a Limit, a node stops
/// early (fewer actual rows than estimated by design) unless such a node sits in between.
/// Sort and Hash always do; Aggregate and SetOp only with a hashed (or plain / mixed aggregate)
/// strategy — a sorted one streams. Unique, Materialize, Incremental Sort and WindowAgg stream.
const pgReadsWholeInput = (plan: Json): boolean => {
  const nodeType = str(plan["Node Type"]);
  const strategy = str(plan["Strategy"]);
  if (nodeType === "Sort" || nodeType === "Hash") {
    return true;
  }
  if (nodeType === "Aggregate") {
    return strategy !== "Sorted";
  }
  if (nodeType === "SetOp") {
    return strategy === "Hashed";
  }
  return false;
};

const pgTitle = (plan: Json): string => {
  let title = str(plan["Node Type"]) ?? "Unknown";
  const strategy = plan["Strategy"];
  if (typeof strategy === "string" && strategy !== "Plain") {
    title = `${title} (${strategy})`;
  }
  const relation = plan["Relation Name"];
  if (typeof relation === "string") {
    const alias = plan["Alias"];
    title += ` on ${relation}`;
    if (typeof alias === "string" && alias !== relation) {
      title += ` ${alias}`;
    }
  } else if (typeof plan["CTE Name"] === "string") {
    title += ` on ${plan["CTE Name"]}`;
  } else if (typeof plan["Function Name"] === "string") {
    title += ` on ${plan["Function Name"]}()`;
  }
  if (typeof plan["Index Name"] === "string") {
    title += ` using ${plan["Index Name"]}`;
  }
  return title;
};

const pgDetails = (plan: Json, parallel: number): PlanDetail[] => {
  const details: PlanDetail[] = [];
  const planRows = num(plan["Plan Rows"]);
  if (planRows !== null) {
    details.push({ label: "Estimated rows", value: formatNumber(planRows) });
  }
  const actualRows = num(plan["Actual Rows"]);
  const loops = num(plan["Actual Loops"]);
  if (actualRows !== null) {
    details.push({
      label: "Actual rows",
      value:
        loops !== null && loops !== 1
          ? `${formatNumber(actualRows)} × ${formatNumber(loops)} loops`
          : formatNumber(actualRows),
    });
  }
  const total = pgTotalTime(plan, parallel);
  if (total !== null) {
    details.push({ label: "Time", value: formatMs(total) });
  }
  const cost = num(plan["Total Cost"]);
  if (cost !== null) {
    details.push({ label: "Cost", value: formatNumber(cost) });
  }
  const hit = num(plan["Shared Hit Blocks"]);
  const read = num(plan["Shared Read Blocks"]);
  if ((hit ?? 0) > 0 || (read ?? 0) > 0) {
    details.push({
      label: "Buffers",
      value: `shared hit=${formatNumber(hit ?? 0)} read=${formatNumber(read ?? 0)}`,
    });
  }
  // A sort or hash that spilled to disk: the most common reason a node is slow
  const tempRead = num(plan["Temp Read Blocks"]);
  const tempWritten = num(plan["Temp Written Blocks"]);
  if ((tempRead ?? 0) > 0 || (tempWritten ?? 0) > 0) {
    details.push({
      label: "Temp",
      value: `read=${formatNumber(tempRead ?? 0)} written=${formatNumber(tempWritten ?? 0)}`,
    });
  }
  for (const key of ["Index Cond", "Recheck Cond", "Hash Cond", "Merge Cond", "Join Filter", "Filter"]) {
    const cond = plan[key];
    if (typeof cond === "string") {
      details.push({ label: key, value: cond });
    }
  }
  const removed = num(plan["Rows Removed by Filter"]);
  if (removed !== null && removed > 0) {
    details.push({ label: "Rows removed by filter", value: formatNumber(removed) });
  }
  const sortKey = plan["Sort Key"];
  if (Array.isArray(sortKey) && sortKey.length > 0) {
    details.push({ label: "Sort key", value: sortKey.map(String).join(", ") });
  }
  if (typeof plan["Sort Method"] === "string") {
    details.push({ label: "Sort method", value: String(plan["Sort Method"]) });
  }
  return details;
};

/// Whether estimated and actual rows (both per loop) differ by MISESTIMATE_RATIO or more.
/// Zero is treated as one so that "estimated 1, got 0" is not flagged as an infinite error.
/// Other values are compared as they are: PostgreSQL 18 reports fractional actual rows per
/// loop (0.05 against an estimate of 1 is 20x off).
export const isMisestimate = (estimated: number, actual: number): boolean => {
  const e = estimated <= 0 ? 1 : estimated;
  const a = actual <= 0 ? 1 : actual;
  return Math.max(e, a) / Math.min(e, a) >= MISESTIMATE_RATIO;
};

const postgresTree = (top: Json): PlanTree => {
  const count = nodeCounter();
  // Self time of every node, to find the heaviest after the walk.
  const selfTimes = new Map<PlanNode, number>();
  /// `underLimit`: a Limit above with no blocking node in between (this node may stop early).
  /// `parallel`: processes running this part side by side (1 outside a Gather).
  const walk = (
    plan: Json,
    id: string,
    depth: number,
    underLimit: boolean,
    parallel: number,
  ): PlanNode => {
    count();
    const nodeType = str(plan["Node Type"]) ?? "";
    const childLimit = nodeType === "Limit" ? true : pgReadsWholeInput(plan) ? false : underLimit;
    const childParallel =
      nodeType === "Gather" || nodeType === "Gather Merge"
        ? (num(plan["Workers Launched"]) ?? num(plan["Workers Planned"]) ?? 0) + 1
        : parallel;
    const childPlans = depth < MAX_DEPTH && Array.isArray(plan.Plans) ? plan.Plans.filter(isObject) : [];
    const children = childPlans.map((child, i) =>
      walk(child, `${id}.${i}`, depth + 1, childLimit, childParallel),
    );
    const planRows = num(plan["Plan Rows"]);
    const actualRows = num(plan["Actual Rows"]);
    // A node that never ran ("never executed": loops 0) has nothing to compare.
    const ran = (num(plan["Actual Loops"]) ?? 0) > 0;
    const node: PlanNode = {
      id,
      title: pgTitle(plan),
      details: pgDetails(plan, parallel),
      children,
      misestimated:
        ran &&
        !underLimit &&
        !PG_NO_ROW_COUNT.has(nodeType) &&
        planRows !== null &&
        actualRows !== null &&
        isMisestimate(planRows, actualRows),
      heaviest: false,
    };
    const total = pgTotalTime(plan, parallel);
    if (total !== null) {
      const childTotal = childPlans.reduce(
        (sum, child) => sum + (pgTotalTime(child, childParallel) ?? 0),
        0,
      );
      // InitPlan / SubPlan children are not always part of the parent's time; the clamp at 0
      // keeps such an oddity from producing a negative self time.
      selfTimes.set(node, Math.max(total - childTotal, 0));
    }
    return node;
  };
  const root = walk(top.Plan as Json, "0", 0, false, 1);
  markHeaviest(selfTimes);
  // Self time is the most useful single number of the heaviest node, so show it there.
  for (const [node, self] of selfTimes) {
    if (node.heaviest) {
      node.details.push({ label: "Self time", value: formatMs(self) });
    }
  }
  const summary: PlanDetail[] = [];
  const planning = num(top["Planning Time"]);
  if (planning !== null) {
    summary.push({ label: "Planning", value: formatMs(planning) });
  }
  const execution = num(top["Execution Time"]);
  if (execution !== null) {
    summary.push({ label: "Execution", value: formatMs(execution) });
  }
  // JIT compilation is reported outside the node timings and can dominate a short query
  if (isObject(top.JIT)) {
    const jit = top.JIT;
    const timing = isObject(jit.Timing) ? jit.Timing : {};
    const total = num(timing.Total);
    const functions = num(jit.Functions);
    const phases = (["Generation", "Inlining", "Optimization", "Emission"] as const)
      .map((phase) => {
        // PostgreSQL 17 reports Generation as an object with a Total
        const value = isObject(timing[phase]) ? num((timing[phase] as Json).Total) : num(timing[phase]);
        return value !== null ? `${phase.toLowerCase()} ${formatMs(value)}` : null;
      })
      .filter(Boolean);
    const parts = [
      total !== null ? formatMs(total) : null,
      functions !== null ? `${formatNumber(functions)} functions` : null,
      phases.length > 0 ? `(${phases.join(", ")})` : null,
    ].filter(Boolean);
    if (parts.length > 0) {
      summary.push({ label: "JIT", value: parts.join(" ") });
    }
  }
  // Trigger time (FK checks, AFTER triggers) is reported outside the node timings and can be
  // most of the execution time of a write, so it is kept (it also reaches the AI's Analyze).
  if (Array.isArray(top.Triggers)) {
    for (const trigger of top.Triggers.filter(isObject).slice(0, 50)) {
      const name = str(trigger["Trigger Name"]) ?? "trigger";
      const relation = str(trigger["Relation"]);
      const time = num(trigger["Time"]);
      const calls = num(trigger["Calls"]);
      const parts = [time !== null ? formatMs(time) : null, calls !== null ? `${formatNumber(calls)} calls` : null]
        .filter(Boolean)
        .join(", ");
      summary.push({
        label: `Trigger ${name}${relation ? ` on ${relation}` : ""}`,
        value: parts || "-",
      });
    }
  }
  return { engine: "postgres", root, summary };
};

/// Marks the node with the largest weight (ties: the first in walk order). A plan without any
/// positive weight (no ANALYZE, all zero) marks nothing.
const markHeaviest = (weights: Map<PlanNode, number>) => {
  let best: PlanNode | null = null;
  let bestWeight = 0;
  for (const [node, weight] of weights) {
    if (weight > bestWeight) {
      best = node;
      bestWeight = weight;
    }
  }
  if (best) {
    best.heaviest = true;
  }
};

// ---------------------------------------------------------------------------
// MySQL

/// Keys of a MySQL plan object that are attributes of the node itself, not child operations.
const MYSQL_SKIP_KEYS = new Set([
  "cost_info",
  "used_columns",
  "possible_keys",
  "used_key_parts",
  "ref",
  "key_length",
  "attached_condition",
  "message",
]);

const mysqlCost = (obj: Json, key: string): number | null =>
  isObject(obj.cost_info) ? num(obj.cost_info[key]) : null;

const mysqlTitle = (name: string, obj: Json): string => {
  if (typeof obj.table_name === "string") {
    const access = typeof obj.access_type === "string" ? ` (${obj.access_type})` : "";
    return `table ${obj.table_name}${access}`;
  }
  if (name === "query_block" && obj.select_id !== undefined) {
    return `query_block #${String(obj.select_id)}`;
  }
  return name;
};

const mysqlDetails = (obj: Json): PlanDetail[] => {
  const details: PlanDetail[] = [];
  if (typeof obj.key === "string") {
    details.push({ label: "Key", value: obj.key });
  }
  const scan = num(obj.rows_examined_per_scan);
  if (scan !== null) {
    details.push({ label: "Rows examined per scan", value: formatNumber(scan) });
  }
  const produced = num(obj.rows_produced_per_join);
  if (produced !== null) {
    details.push({ label: "Rows produced per join", value: formatNumber(produced) });
  }
  const filtered = num(obj.filtered);
  if (filtered !== null) {
    details.push({ label: "Filtered", value: `${formatNumber(filtered)}%` });
  }
  if (isObject(obj.cost_info)) {
    const parts = Object.entries(obj.cost_info)
      .filter(([, v]) => num(v) !== null)
      .map(([k, v]) => `${k}=${formatNumber(num(v) as number)}`);
    if (parts.length > 0) {
      details.push({ label: "Cost", value: parts.join(" ") });
    }
  }
  for (const flag of ["using_filesort", "using_temporary_table", "using_index", "using_join_buffer"]) {
    const v = obj[flag];
    if (v === true) {
      details.push({ label: flag.replaceAll("_", " "), value: "yes" });
    } else if (typeof v === "string") {
      details.push({ label: flag.replaceAll("_", " "), value: v });
    }
  }
  if (typeof obj.attached_condition === "string") {
    details.push({ label: "Condition", value: obj.attached_condition });
  }
  if (typeof obj.message === "string") {
    details.push({ label: "Message", value: obj.message });
  }
  return details;
};

const mysqlTree = (queryBlock: Json): PlanTree => {
  const count = nodeCounter();
  const ownCosts = new Map<PlanNode, number>();
  const walk = (name: string, obj: Json, id: string, depth: number): PlanNode => {
    count();
    const children: PlanNode[] = [];
    if (depth < MAX_DEPTH) {
      for (const [key, value] of Object.entries(obj)) {
        if (MYSQL_SKIP_KEYS.has(key)) {
          continue;
        }
        if (isObject(value)) {
          children.push(walk(key, value, `${id}.${children.length}`, depth + 1));
        } else if (Array.isArray(value)) {
          for (const item of value) {
            if (!isObject(item)) {
              continue;
            }
            // nested_loop: [{ table: {...} }, ...] — collapse the wrapper into the table node.
            const keys = Object.keys(item);
            const inner = keys.length === 1 && isObject(item[keys[0]]) ? item[keys[0]] : null;
            children.push(
              inner
                ? walk(keys[0], inner as Json, `${id}.${children.length}`, depth + 1)
                : walk(key, item, `${id}.${children.length}`, depth + 1),
            );
          }
        }
      }
    }
    const node: PlanNode = {
      id,
      title: mysqlTitle(name, obj),
      details: mysqlDetails(obj),
      children,
      misestimated: false,
      heaviest: false,
    };
    // A table access has its own read + eval cost; of the operations above it, only a sort
    // (ORDER BY / GROUP BY / DISTINCT) has a cost of its own (`sort_cost`), the rest carry the
    // cumulative cost of their inputs.
    if (typeof obj.table_name === "string") {
      const own = (mysqlCost(obj, "read_cost") ?? 0) + (mysqlCost(obj, "eval_cost") ?? 0);
      ownCosts.set(node, own);
    } else {
      const sort = mysqlCost(obj, "sort_cost");
      if (sort !== null) {
        ownCosts.set(node, sort);
      }
    }
    return node;
  };
  const root = walk("query_block", queryBlock, "0", 0);
  markHeaviest(ownCosts);
  const summary: PlanDetail[] = [];
  const queryCost = mysqlCost(queryBlock, "query_cost");
  if (queryCost !== null) {
    summary.push({ label: "Query cost", value: formatNumber(queryCost) });
  }
  return { engine: "mysql", root, summary };
};

/// MySQL `EXPLAIN FORMAT=JSON` with `explain_json_format_version = 2` (the default from 9.5): a
/// tree of `operation` nodes with `inputs`. Estimated rows and cumulative costs only (no actuals,
/// so nothing is `misestimated`); the heaviest node is the largest own cost (its total minus the
/// totals of its inputs).
const mysqlV2Tree = (top: Json): PlanTree => {
  const count = nodeCounter();
  const ownCosts = new Map<PlanNode, number>();
  const walk = (obj: Json, id: string, depth: number): PlanNode => {
    count();
    const inputs =
      depth < MAX_DEPTH && Array.isArray(obj.inputs) ? obj.inputs.filter(isObject) : [];
    const children = inputs.map((input, i) => walk(input, `${id}.${i}`, depth + 1));
    const details: PlanDetail[] = [];
    for (const [key, label] of [
      ["access_type", "Access type"],
      ["table_name", "Table"],
      ["index_name", "Key"],
      ["condition", "Condition"],
    ] as const) {
      const value = str(obj[key]);
      if (value !== null) {
        details.push({ label, value });
      }
    }
    const rows = num(obj.estimated_rows);
    if (rows !== null) {
      details.push({ label: "Estimated rows", value: formatNumber(rows) });
    }
    const total = num(obj.estimated_total_cost);
    if (total !== null) {
      details.push({ label: "Cost", value: formatNumber(total) });
    }
    const node: PlanNode = {
      id,
      title: str(obj.operation) ?? "operation",
      details,
      children,
      misestimated: false,
      heaviest: false,
    };
    if (total !== null) {
      const inputTotal = inputs.reduce((sum, input) => sum + (num(input.estimated_total_cost) ?? 0), 0);
      ownCosts.set(node, Math.max(total - inputTotal, 0));
    }
    return node;
  };
  const root = walk(top, "0", 0);
  markHeaviest(ownCosts);
  const summary: PlanDetail[] = [];
  const cost = num(top.estimated_total_cost);
  if (cost !== null) {
    summary.push({ label: "Query cost", value: formatNumber(cost) });
  }
  return { engine: "mysql", root, summary };
};

// ---------------------------------------------------------------------------
// Text for the AI

/// Indented text of a plan tree, handed to the AI's Analyze instead of the raw JSON (the JSON
/// of an ANALYZE plan repeats every key on every node and costs several times the tokens).
export const planTreeToText = (tree: PlanTree): string => {
  const lines: string[] = [];
  if (tree.summary.length > 0) {
    lines.push(tree.summary.map((d) => `${d.label}: ${d.value}`).join(", "));
  }
  const walk = (node: PlanNode, depth: number) => {
    const indent = "  ".repeat(depth);
    const marks = [
      node.heaviest ? "[heaviest]" : null,
      node.misestimated ? "[row estimate off by 10x+]" : null,
    ].filter(Boolean);
    lines.push(`${indent}-> ${node.title}${marks.length > 0 ? ` ${marks.join(" ")}` : ""}`);
    for (const d of node.details) {
      lines.push(`${indent}     ${d.label}: ${d.value}`);
    }
    for (const child of node.children) {
      walk(child, depth + 1);
    }
  };
  walk(tree.root, 0);
  return lines.join("\n");
};

/// Ids of every node that has children (to expand or collapse all at once).
export const foldableIds = (tree: PlanTree): string[] => {
  const ids: string[] = [];
  const walk = (node: PlanNode) => {
    if (node.children.length > 0) {
      ids.push(node.id);
      node.children.forEach(walk);
    }
  };
  walk(tree.root);
  return ids;
};
