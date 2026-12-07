import { test } from "node:test";
import assert from "node:assert/strict";
import {
  MAX_NODES,
  foldableIds,
  isMisestimate,
  parsePlanTree,
  planTreeToText,
  type PlanNode,
} from "../src/lib/planTree.ts";

// Output of `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)` on PostgreSQL 16 (trimmed to the keys used).
const PG_PLAN = [
  {
    Plan: {
      "Node Type": "Hash Join",
      "Join Type": "Inner",
      "Total Cost": 35.5,
      "Plan Rows": 10,
      "Actual Total Time": 12.5,
      "Actual Rows": 980,
      "Actual Loops": 1,
      "Hash Cond": "(o.customer_id = c.id)",
      "Shared Hit Blocks": 12,
      "Shared Read Blocks": 3,
      Plans: [
        {
          "Node Type": "Seq Scan",
          "Parent Relationship": "Outer",
          "Relation Name": "orders",
          Alias: "o",
          "Total Cost": 20,
          "Plan Rows": 1000,
          "Actual Total Time": 9.0,
          "Actual Rows": 1000,
          "Actual Loops": 1,
          Filter: "(status = 'paid'::text)",
          "Rows Removed by Filter": 20,
          "Shared Hit Blocks": 10,
          "Shared Read Blocks": 3,
        },
        {
          "Node Type": "Hash",
          "Parent Relationship": "Inner",
          "Total Cost": 10,
          "Plan Rows": 50,
          "Actual Total Time": 1.5,
          "Actual Rows": 50,
          "Actual Loops": 1,
          Plans: [
            {
              "Node Type": "Index Scan",
              "Relation Name": "customers",
              Alias: "c",
              "Index Name": "customers_pkey",
              "Total Cost": 8,
              "Plan Rows": 50,
              "Actual Total Time": 0.25,
              "Actual Rows": 0,
              "Actual Loops": 4,
              "Index Cond": "(id > 10)",
            },
          ],
        },
      ],
    },
    Planning: { "Shared Hit Blocks": 4 },
    "Planning Time": 0.2,
    Triggers: [],
    "Execution Time": 12.9,
  },
];

// Output of `EXPLAIN FORMAT=JSON` on MySQL 8.0 (trimmed).
const MYSQL_PLAN = {
  query_block: {
    select_id: 1,
    cost_info: { query_cost: "1210.50" },
    ordering_operation: {
      using_filesort: true,
      nested_loop: [
        {
          table: {
            table_name: "o",
            access_type: "ALL",
            possible_keys: ["idx_customer"],
            rows_examined_per_scan: 1000,
            rows_produced_per_join: 100,
            filtered: "10.00",
            cost_info: { read_cost: "90.00", eval_cost: "10.00", prefix_cost: "100.00" },
            used_columns: ["id", "customer_id", "status"],
            attached_condition: "(`shop`.`o`.`status` = 'paid')",
          },
        },
        {
          table: {
            table_name: "c",
            access_type: "eq_ref",
            key: "PRIMARY",
            rows_examined_per_scan: 1,
            rows_produced_per_join: 100,
            filtered: "100.00",
            cost_info: { read_cost: "25.00", eval_cost: "10.00", prefix_cost: "135.00" },
          },
        },
      ],
    },
  },
};

const pgResult = (cell: unknown) => ({ columns: ["QUERY PLAN"], rows: [[cell]] });

const titles = (node: PlanNode): string[] => [node.title, ...node.children.flatMap(titles)];

const find = (node: PlanNode, prefix: string): PlanNode => {
  const all: PlanNode[] = [];
  const walk = (n: PlanNode) => {
    all.push(n);
    n.children.forEach(walk);
  };
  walk(node);
  const hit = all.find((n) => n.title === prefix) ?? all.find((n) => n.title.startsWith(prefix));
  assert.ok(hit, `no node starting with ${prefix}`);
  return hit;
};

test("a PostgreSQL JSON plan becomes a tree with relations, aliases and indexes in the titles", () => {
  const tree = parsePlanTree(pgResult(PG_PLAN));
  assert.ok(tree);
  assert.equal(tree.engine, "postgres");
  assert.deepEqual(titles(tree.root), [
    "Hash Join",
    "Seq Scan on orders o",
    "Hash",
    "Index Scan on customers c using customers_pkey",
  ]);
  assert.deepEqual(tree.summary, [
    { label: "Planning", value: "0.2 ms" },
    { label: "Execution", value: "12.9 ms" },
  ]);
});

test("the PostgreSQL plan cell is also read when the driver returns it as a string", () => {
  const tree = parsePlanTree(pgResult(JSON.stringify(PG_PLAN)));
  assert.ok(tree);
  assert.equal(tree.root.title, "Hash Join");
});

test("PostgreSQL nodes show estimated / actual rows with loops, time and buffers", () => {
  const tree = parsePlanTree(pgResult(PG_PLAN))!;
  const scan = find(tree.root, "Index Scan");
  const detail = (label: string) => scan.details.find((d) => d.label === label)?.value;
  assert.equal(detail("Estimated rows"), "50");
  assert.equal(detail("Actual rows"), "0 × 4 loops");
  // Actual Total Time is per loop: 0.25 ms × 4 loops
  assert.equal(detail("Time"), "1 ms");
  assert.equal(detail("Index Cond"), "(id > 10)");
  const join = tree.root.details.find((d) => d.label === "Buffers")?.value;
  assert.equal(join, "shared hit=12 read=3");
});

test("nodes whose row estimate is off by 10x or more are flagged, others are not", () => {
  const tree = parsePlanTree(pgResult(PG_PLAN))!;
  // estimated 10, actual 980
  assert.equal(tree.root.misestimated, true);
  // estimated 50, actual 0 (treated as 1) = 50x
  assert.equal(find(tree.root, "Index Scan").misestimated, true);
  assert.equal(find(tree.root, "Seq Scan").misestimated, false);
  assert.equal(find(tree.root, "Hash").misestimated, false);
});

test("the node with the largest self time is the only heaviest one", () => {
  const tree = parsePlanTree(pgResult(PG_PLAN))!;
  // Self times: Hash Join 12.5 - 9 - 1.5 = 2, Seq Scan 9, Hash 1.5 - 1 = 0.5, Index Scan 1
  const heaviest = titles(tree.root).filter((t) => find(tree.root, t).heaviest);
  assert.deepEqual(heaviest, ["Seq Scan on orders o"]);
  assert.equal(
    find(tree.root, "Seq Scan").details.find((d) => d.label === "Self time")?.value,
    "9 ms",
  );
});

test("a plan without ANALYZE has no actuals, so nothing is flagged", () => {
  const plan = [{ Plan: { "Node Type": "Seq Scan", "Relation Name": "t", "Plan Rows": 1000, "Total Cost": 5 } }];
  const tree = parsePlanTree(pgResult(plan))!;
  assert.equal(tree.root.misestimated, false);
  assert.equal(tree.root.heaviest, false);
  assert.deepEqual(tree.summary, []);
});

test("a node that never executed is not flagged as misestimated", () => {
  const plan = [
    { Plan: { "Node Type": "Seq Scan", "Plan Rows": 1000, "Actual Rows": 0, "Actual Loops": 0, "Actual Total Time": 0 } },
  ];
  assert.equal(parsePlanTree(pgResult(plan))!.root.misestimated, false);
});

test("a MySQL JSON plan becomes a tree; nested_loop entries are collapsed into table nodes", () => {
  const tree = parsePlanTree({ columns: ["EXPLAIN"], rows: [[JSON.stringify(MYSQL_PLAN)]] });
  assert.ok(tree);
  assert.equal(tree.engine, "mysql");
  assert.deepEqual(titles(tree.root), [
    "query_block #1",
    "ordering_operation",
    "table o (ALL)",
    "table c (eq_ref)",
  ]);
  assert.deepEqual(tree.summary, [{ label: "Query cost", value: "1,210.5" }]);
  const o = find(tree.root, "table o");
  const detail = (label: string) => o.details.find((d) => d.label === label)?.value;
  assert.equal(detail("Rows examined per scan"), "1,000");
  assert.equal(detail("Cost"), "read_cost=90 eval_cost=10 prefix_cost=100");
  assert.equal(detail("Condition"), "(`shop`.`o`.`status` = 'paid')");
  const ordering = find(tree.root, "ordering_operation");
  assert.equal(ordering.details.find((d) => d.label === "using filesort")?.value, "yes");
});

test("the MySQL table with the largest own cost (read + eval) is the heaviest", () => {
  const tree = parsePlanTree({ columns: ["EXPLAIN"], rows: [[MYSQL_PLAN]] })!;
  assert.equal(find(tree.root, "table o").heaviest, true);
  assert.equal(find(tree.root, "table c").heaviest, false);
  assert.equal(tree.root.heaviest, false);
});

test("results that are not a JSON plan yield null (text plans, other engines, broken JSON)", () => {
  assert.equal(parsePlanTree(null), null);
  // PostgreSQL text plan: one row per line
  assert.equal(
    parsePlanTree({ columns: ["QUERY PLAN"], rows: [["Seq Scan on t  (cost=0.00..1.00 rows=1 width=4)"], ["Planning Time: 0.1 ms"]] }),
    null,
  );
  assert.equal(parsePlanTree(pgResult("Seq Scan on t")), null);
  assert.equal(parsePlanTree(pgResult("{not json")), null);
  assert.equal(parsePlanTree(pgResult({ something: 1 })), null);
  // SQLite EXPLAIN QUERY PLAN
  assert.equal(parsePlanTree({ columns: ["id", "parent", "notused", "detail"], rows: [[2, 0, 0, "SCAN t"]] }), null);
});

test("a deeply nested plan does not overflow the stack", () => {
  let plan: Record<string, unknown> = { "Node Type": "Result" };
  for (let i = 0; i < 5000; i++) {
    plan = { "Node Type": "Subquery Scan", Plans: [plan] };
  }
  const tree = parsePlanTree(pgResult([{ Plan: plan }]));
  assert.ok(tree);
});

test("the text for the AI keeps the structure, the marks and the details", () => {
  const tree = parsePlanTree(pgResult(PG_PLAN))!;
  const text = planTreeToText(tree);
  const lines = text.split("\n");
  assert.equal(lines[0], "Planning: 0.2 ms, Execution: 12.9 ms");
  assert.equal(lines[1], "-> Hash Join [row estimate off by 10x+]");
  assert.ok(lines.includes("  -> Seq Scan on orders o [heaviest]"));
  assert.ok(lines.includes("    -> Index Scan on customers c using customers_pkey [row estimate off by 10x+]"));
  assert.ok(lines.includes("       Filter: (status = 'paid'::text)"));
  // Much shorter than the JSON it came from
  assert.ok(text.length < JSON.stringify(PG_PLAN).length);
});

test("foldable ids are the nodes with children", () => {
  const tree = parsePlanTree(pgResult(PG_PLAN))!;
  assert.deepEqual(foldableIds(tree), ["0", "0.1"]);
});

test("PostgreSQL 18 fractional actual rows are compared as they are", () => {
  assert.equal(isMisestimate(1, 0.05), true);
  assert.equal(isMisestimate(1, 0.5), false);
});

test("nodes below a Limit (without a blocking node between) and bitmap AND / OR are not flagged", () => {
  const plan = [
    {
      Plan: {
        "Node Type": "Limit", "Plan Rows": 10, "Actual Rows": 10, "Actual Loops": 1, "Actual Total Time": 1,
        Plans: [
          {
            "Node Type": "Seq Scan", "Relation Name": "big", "Plan Rows": 100000, "Actual Rows": 10, "Actual Loops": 1, "Actual Total Time": 0.5,
          },
        ],
      },
    },
  ];
  const tree = parsePlanTree(pgResult(plan))!;
  assert.equal(find(tree.root, "Seq Scan").misestimated, false);
  // A Sort in between reads everything: the scan below it is compared again
  const sorted = [
    {
      Plan: {
        "Node Type": "Limit", "Actual Loops": 1, "Actual Total Time": 5,
        Plans: [{
          "Node Type": "Sort", "Actual Loops": 1, "Actual Total Time": 4,
          Plans: [{ "Node Type": "Seq Scan", "Plan Rows": 100000, "Actual Rows": 10, "Actual Loops": 1, "Actual Total Time": 1 }],
        }],
      },
    },
  ];
  assert.equal(find(parsePlanTree(pgResult(sorted))!.root, "Seq Scan").misestimated, true);
  const bitmap = [{ Plan: { "Node Type": "BitmapAnd", "Plan Rows": 500, "Actual Rows": 0, "Actual Loops": 1, "Actual Total Time": 1 } }];
  assert.equal(parsePlanTree(pgResult(bitmap))!.root.misestimated, false);
});

test("times inside a Gather are divided by the processes running side by side", () => {
  const plan = [
    {
      Plan: {
        "Node Type": "Gather", "Workers Planned": 2, "Workers Launched": 2, "Actual Loops": 1, "Actual Total Time": 100,
        Plans: [
          { "Node Type": "Seq Scan", "Parallel Aware": true, "Relation Name": "t", "Actual Loops": 3, "Actual Total Time": 90 },
        ],
      },
    },
  ];
  const tree = parsePlanTree(pgResult(plan))!;
  const scan = find(tree.root, "Seq Scan on t");
  assert.equal(scan.details.find((d) => d.label === "Time")?.value, "90 ms");
  // Gather self time 100 - 90 = 10, scan 90: the scan is the heaviest
  assert.equal(scan.heaviest, true);
});

test("PostgreSQL trigger timings are kept in the summary (and the AI text)", () => {
  const plan = [
    {
      Plan: { "Node Type": "ModifyTable", Operation: "Insert", "Relation Name": "orders", "Actual Loops": 1, "Actual Total Time": 1 },
      Triggers: [{ "Trigger Name": "audit_orders", Relation: "orders", Time: 999.5, Calls: 3 }],
      "Execution Time": 1000.6,
    },
  ];
  const tree = parsePlanTree(pgResult(plan))!;
  assert.deepEqual(tree.summary.at(-1), { label: "Trigger audit_orders on orders", value: "999.5 ms, 3 calls" });
  assert.match(planTreeToText(tree), /Trigger audit_orders on orders: 999\.5 ms, 3 calls/);
});

test("PostgreSQL JIT timings are kept in the summary", () => {
  const plan = [
    {
      Plan: { "Node Type": "Aggregate", Strategy: "Plain", "Actual Loops": 1, "Actual Total Time": 7.3 },
      JIT: { Functions: 3, Timing: { Generation: 1.259, Inlining: 0, Optimization: 0.797, Emission: 5.048, Total: 7.104 } },
      "Execution Time": 7.416,
    },
  ];
  const tree = parsePlanTree(pgResult(plan))!;
  assert.deepEqual(tree.summary.at(-1), {
    label: "JIT",
    value: "7.104 ms 3 functions (generation 1.259 ms, inlining 0 ms, optimization 0.797 ms, emission 5.048 ms)",
  });
});

test("streaming nodes (Unique, Materialize, sorted Aggregate) keep the Limit suppression", () => {
  const under = (nodeType: string, strategy?: string) => [
    {
      Plan: {
        "Node Type": "Limit", "Actual Loops": 1, "Actual Total Time": 1,
        Plans: [{
          "Node Type": nodeType, ...(strategy ? { Strategy: strategy } : {}), "Actual Loops": 1, "Actual Total Time": 1,
          Plans: [{ "Node Type": "Index Only Scan", "Plan Rows": 100000, "Actual Rows": 10, "Actual Loops": 1, "Actual Total Time": 0.5 }],
        }],
      },
    },
  ];
  const flagged = (nodeType: string, strategy?: string) =>
    find(parsePlanTree(pgResult(under(nodeType, strategy)))!.root, "Index Only Scan").misestimated;
  assert.equal(flagged("Unique"), false);
  assert.equal(flagged("Materialize"), false);
  assert.equal(flagged("Aggregate", "Sorted"), false);
  assert.equal(flagged("SetOp", "Sorted"), false);
  assert.equal(flagged("Aggregate", "Hashed"), true);
  assert.equal(flagged("SetOp", "Hashed"), true);
  assert.equal(flagged("Hash"), true);
});

test("temp blocks of a spilling node are shown", () => {
  const plan = [{ Plan: { "Node Type": "Sort", "Temp Read Blocks": 120, "Temp Written Blocks": 120 } }];
  const tree = parsePlanTree(pgResult(plan))!;
  assert.equal(tree.root.details.find((d) => d.label === "Temp")?.value, "read=120 written=120");
});

test("several PostgreSQL plans (rule rewrite) and data that only looks like a plan keep the table", () => {
  const one = PG_PLAN[0];
  assert.equal(parsePlanTree(pgResult([one, one])), null);
  assert.equal(parsePlanTree(pgResult([{ Plan: { "Node Type": 5 } }])), null);
  assert.equal(parsePlanTree(pgResult({ query_block: { report_id: 42 } })), null);
  assert.equal(parsePlanTree(pgResult({ operation: "x" })), null);
});

test("a plan with more than MAX_NODES nodes keeps the table", () => {
  const plans = Array.from({ length: MAX_NODES + 1 }, () => ({ "Node Type": "Result" }));
  assert.equal(parsePlanTree(pgResult([{ Plan: { "Node Type": "Append", Plans: plans } }])), null);
});

test("a MySQL sort with the largest own cost is the heaviest", () => {
  const plan = {
    query_block: {
      select_id: 1,
      ordering_operation: {
        cost_info: { sort_cost: "100.00" },
        table: { table_name: "t", access_type: "ALL", cost_info: { read_cost: "3.00", eval_cost: "2.00" } },
      },
    },
  };
  const tree = parsePlanTree({ columns: ["EXPLAIN"], rows: [[plan]] })!;
  assert.equal(find(tree.root, "ordering_operation").heaviest, true);
  assert.equal(find(tree.root, "table t").heaviest, false);
});

test("MySQL JSON format version 2 (9.5+) becomes a tree of operations", () => {
  const plan = {
    query: "/* select#1 */ select ...",
    operation: "Sort: o.created_at",
    query_type: "select",
    estimated_rows: 100,
    estimated_total_cost: 160,
    inputs: [
      {
        operation: "Nested loop inner join",
        estimated_rows: 100,
        estimated_total_cost: 135,
        inputs: [
          { operation: "Table scan on o", access_type: "table", table_name: "orders", estimated_rows: 1000, estimated_total_cost: 100 },
          { operation: "Single-row index lookup on c using PRIMARY", access_type: "index", table_name: "customers", index_name: "PRIMARY", estimated_rows: 1, estimated_total_cost: 0.25 },
        ],
      },
    ],
  };
  const tree = parsePlanTree({ columns: ["EXPLAIN"], rows: [[JSON.stringify(plan)]] });
  assert.ok(tree);
  assert.equal(tree.engine, "mysql");
  assert.deepEqual(titles(tree.root), [
    "Sort: o.created_at",
    "Nested loop inner join",
    "Table scan on o",
    "Single-row index lookup on c using PRIMARY",
  ]);
  // Own costs: sort 25, join 34.75, scan 100, lookup 0.25
  assert.equal(find(tree.root, "Table scan on o").heaviest, true);
  assert.deepEqual(tree.summary, [{ label: "Query cost", value: "160" }]);
});

test("isMisestimate is symmetric and treats zero as one", () => {
  assert.equal(isMisestimate(10, 100), true);
  assert.equal(isMisestimate(100, 10), true);
  assert.equal(isMisestimate(10, 99), false);
  assert.equal(isMisestimate(1, 0), false);
  assert.equal(isMisestimate(0, 10), true);
});
