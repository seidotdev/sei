// Each question is asked of a small sample whose answer is known. It needs the database that the analysis
// runs on: CLICKHOUSE="docker run -i --rm clickhouse/clickhouse-server:<version> clickhouse local"
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { before, test } from "node:test";

const DAY = 86_400_000;
const today = Math.floor(Date.now() / DAY) * DAY;
const skip = !process.env.CLICKHOUSE && "CLICKHOUSE is not set";
const rows = [];

/** Something that happened so many days ago, at noon if nothing else is said. */
function put(space, ago, event, props = {}, more = {}) {
  const timestamp = new Date(today - ago * DAY + 12 * 3_600_000).toISOString();
  rows.push({ uuid: crypto.randomUUID(), event, timestamp, distinct_id: space, properties: JSON.stringify({ version: "0.3.0", ...props }), ...more });
}
const run = (space, ago, task, outcome, more) => put(space, ago, "run_daily", { task, run: crypto.randomUUID(), outcome, ...more });
const day = (space, ago, runs, more) => put(space, ago, "space_daily", { runs, usage: "reported", ...more });

function ask(file) {
  const [program, ...args] = process.env.CLICKHOUSE.split(" ");
  const input = `CREATE TABLE events (uuid UUID, event String, timestamp DateTime64(3,'UTC'), distinct_id String, properties String) ENGINE=Memory;
    SET date_time_input_format='best_effort', session_timezone='UTC', output_format_json_quote_64bit_integers=0;
    INSERT INTO events VALUES ${rows.map((row) => `(${[row.uuid, row.event, row.timestamp, row.distinct_id, row.properties].map((is) => `'${is}'`)})`)};
    ${readFileSync(new URL(file, import.meta.url), "utf8").trim()} FORMAT JSONEachRow;`;
  const out = spawnSync(program, [...args, "--multiquery"], { input, encoding: "utf8" });
  assert.equal(out.status, 0, out.stderr);
  return out.stdout.trim().split("\n").filter(Boolean).map((line) => JSON.parse(line));
}
const sum = (all, field) => all.reduce((n, row) => n + Number(row[field]), 0);
const sums = (all, ...fields) => fields.map((field) => sum(all, field));

before(() => {
  // Goes all the way with one Task, over the end of a month and with a try that failed.
  put("whole", 60, "space_created");
  put("whole", 60, "project_added", { surface: "local" });
  put("whole", 59, "task_created", { surface: "local", task: "w1" });
  run("whole", 59, "w1", "open");
  run("whole", 58, "w1", "faulted");
  run("whole", 40, "w1", "completed", { goal: "later" });
  put("whole", 39, "task_accepted", { surface: "device", task: "w1" });
  put("whole", 39, "delivery_completed", { task: "w1" });
  // One Task was completed and another accepted and delivered, by the same Session.
  put("split", 60, "space_created");
  run("split", 59, "s1", "completed", { session: "s" });
  run("split", 58, "s2", "failed", { session: "s" });
  put("split", 58, "task_accepted", { surface: "local", task: "s2" });
  put("split", 58, "delivery_completed", { task: "s2" });
  // All of it, but too late to count.
  put("late", 60, "space_created");
  run("late", 20, "l1", "completed");
  put("late", 20, "delivery_completed", { task: "l1" });
  // Began yesterday. And one of which nobody knows when it began.
  put("new", 1, "space_created");
  run("old", 58, "o1", "completed");
  put("old", 58, "delivery_completed", { task: "o1" });

  day("whole", 59, { "codex.open": 1 });
  day("whole", 53, {});
  day("whole", 30, {});
  day("split", 59, { "codex.completed": 1 });
  put("split", 30, "goal_created", { surface: "local" });

  // One Space with very many runs, and two with few, one of which had a fault.
  day("busy", 3, { "codex.completed": 10_000, "codex.open": 5, "claude.cancelled": 2 });
  day("busy", 2, { "codex.completed": 10_000 });
  day("few", 3, { "codex.faulted": 1, "codex.completed": 1 }, { usage: "partial" });
  day("calm", 3, { "codex.completed": 1, "codex.failed": 1, "codex.skipped": 4 });
  day("calm", 3, { "codex.completed": 7 }, { version: "mixed" });
  run("few", 3, "f1", "faulted");
  run("few", 3, "f2", "completed");
  // The answer to it was lost, so it came twice.
  rows.push({ ...rows.at(-1) }, { ...rows.findLast((row) => row.event === "space_daily") });

  for (let n = 0; n < 98; n++) put("busy", 3, "suggestion_accepted", { surface: "local" });
  put("busy", 3, "suggestion_rejected", { surface: "local" });
  put("few", 3, "suggestion_rejected", { surface: "device" });
  put("calm", 3, "suggestion_rejected", { surface: "local" });
  put("calm", 3, "remote_action_completed", { action: "message" });
  put("calm", 3, "patrol_enabled", { surface: "local" });

  put("busy", 9, "update_completed", { from: "0.2.0" });
  put("few", 9, "update_completed", { from: "0.2.0" });
  put("few", 8, "update_rolled_back", { from: "0.3.0", version: "0.2.0" });
});

test("a Space gets as far as one of its Tasks did", { skip }, () => {
  const all = ask("funnel.sql");
  const steps = ["spaces", "added_a_project", "began_work", "completed_a_run", "accepted_that_task", "delivered_that_task"];
  const over = all.filter((row) => Number(row.over));
  assert.deepEqual(sums(over, ...steps), [3, 1, 2, 2, 1, 1]);
  const open = all.filter((row) => !Number(row.over));
  assert.deepEqual(sums(open, ...steps), [1, 0, 0, 0, 0, 0]);
});

test("only who is old enough can have come back", { skip }, () => {
  const all = ask("retention.sql");
  assert.deepEqual(sums(all, "old_enough_1", "active_1", "person_1"), [3, 2, 1]);
  assert.deepEqual(sums(all, "old_enough_7", "active_7", "person_7"), [3, 1, 0]);
  assert.deepEqual(sums(all, "old_enough_30", "active_30", "person_30"), [3, 2, 1]);
});

test("a Space with many runs does not hide a fault of another one", { skip }, () => {
  const all = ask("health.sql");
  const of = (version, harness) => all.find((row) => row.version === version && row.harness === harness);
  const fields = ["spaces", "spaces_with_faults", "spaces_with_failures", "ended", "completed", "failed", "faulted", "cancelled"];
  assert.deepEqual(sums([of("0.3.0", "codex")], ...fields), [3, 1, 1, 20_004, 20_002, 1, 1, 0]);
  assert.deepEqual(sums([of("0.3.0", "claude")], ...fields), [1, 0, 0, 2, 0, 0, 0, 2]);
  assert.deepEqual(sums([of("mixed", "codex")], ...fields), [1, 0, 0, 7, 7, 0, 0, 0]);
  assert.equal(all.length, 3);
});

test("each Space has one voice about suggestions", { skip }, () => {
  const [is] = ask("adoption.sql");
  assert.deepEqual(is, {
    spaces: 5,
    acted_from_a_device: 2,
    set_up_a_patrol: 1,
    asked_to_follow_up: 0,
    connected_a_worker: 0,
    enabled_a_plugin: 0,
    decided_on_suggestions: 3,
    suggestions_accepted: 98,
    suggestions_rejected: 3,
    median_accepted: 0,
  });
});

test("a version is judged by who left it", { skip }, () => {
  assert.deepEqual(ask("updates.sql"), [{ version: "0.3.0", spaces_updated_to_it: 2, spaces_that_left_it: 1 }]);
});

test("what did not arrive is missing, and not zero", { skip }, () => {
  const all = ask("coverage.sql");
  const on = (ago) => {
    const day = new Date(today - ago * DAY).toISOString().slice(0, 10);
    const row = all.find((row) => row.day === day);
    return row && ["spaces", "known", "arrived", "missing", "can_still_come", "spaces_without_all_usage"].map((field) => Number(row[field]));
  };
  assert.deepEqual(on(3), [3, 10_022, 2, 10_020, 1, 1]);
  assert.deepEqual(on(59), [2, 2, 2, 0, 1, 0]);
  assert.equal(on(4), undefined);
});
