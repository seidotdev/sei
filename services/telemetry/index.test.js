import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { beforeEach, mock, test } from "node:test";
import service from "./index.js";

const DAY = 86_400_000;
const hex = (bytes) => Buffer.from(bytes).toString("hex");
const uuid = () => crypto.randomUUID();

let env;
let now;
/** What the analysis was sent, and what it says to that. */
let sent;
let says;

function database() {
  const db = new DatabaseSync(":memory:");
  db.exec(readFileSync(new URL("migrations/0001_registrations.sql", import.meta.url), "utf8"));
  // As D1 answers it.
  const run = (sql, values) => {
    const at = db.prepare(sql);
    if (at.columns().length > 0) return { results: at.all(...values), meta: { changes: 0 } };
    return { results: [], meta: { changes: Number(at.run(...values).changes) } };
  };
  const prepare = (sql, values = []) => ({
    bind: (...values) => prepare(sql, values),
    all: async () => run(sql, values),
    run: async () => run(sql, values),
    first: async () => run(sql, values).results[0] ?? null,
    now: () => run(sql, values),
  });
  return { prepare, batch: async (all) => all.map((one) => one.now()), all: (sql) => db.prepare(sql).all() };
}

const set = (ms) => mock.timers.setTime((now = ms));

beforeEach(() => {
  mock.timers.reset();
  mock.timers.enable({ apis: ["Date"], now: (now = Date.UTC(2027, 0, 10, 12)) });
  sent = [];
  says = (batch) => Response.json({ results: Object.fromEntries(batch.map((e) => [e.uuid, { result: "ok" }])) });
  mock.method(globalThis, "fetch", async (url, init) => {
    const { batch, ...rest } = JSON.parse(init.body);
    sent.push({ url, headers: init.headers, batch, rest });
    return says(batch);
  });
  const free = { limit: async () => ({ success: true }) };
  env = {
    DB: database(),
    REGISTER: free,
    EVENTS: free,
    ALIAS_KEY: "a",
    ANALYSIS_TOKEN: "phc_t",
    ANALYSIS_URL: "https://analysis",
    BILLING_DAY: "1",
    MONTH_EVENTS: "1000",
    RUNS_SHARE: "0.5",
  };
});

async function signer() {
  const { publicKey, privateKey } = await crypto.subtle.generateKey("Ed25519", true, ["sign", "verify"]);
  const key = hex(await crypto.subtle.exportKey("raw", publicKey));
  const sign = async (purpose, body) => {
    body = typeof body === "string" ? body : JSON.stringify(body);
    const text = new TextEncoder().encode(`${purpose}\0${body}`);
    return { key, body, signature: hex(await crypto.subtle.sign("Ed25519", privateKey, text)) };
  };
  return { key, sign };
}

async function post(path, body, headers = {}) {
  const request = new Request(`https://ingest${path}`, {
    method: "POST",
    headers: { "cf-connecting-ip": "192.0.2.1", ...headers },
    body: typeof body === "string" ? body : JSON.stringify(body),
  });
  const answer = await service.fetch(request, env);
  return [answer.status, await answer.json()];
}

/** A Space, as its machine has it. */
async function space(id = uuid(), by = undefined) {
  const { key, sign } = by ?? (await signer());
  const is = { id, key, sign, batch: 0 };
  is.register = async (after = []) =>
    post("/v1/register", await sign("sei-telemetry-register-v1", { v: 1, at_ms: now, space: id, after }));
  is.request = (events, more = {}) =>
    sign("sei-telemetry-events-v1", { v: 1, at_ms: now, batch: ++is.batch, events, ...more });
  is.send = async (events, more) => post("/v1/events", await is.request(events, more));
  is.event = (name, props = {}, more = {}) => ({
    v: 1,
    id: uuid(),
    name,
    at: new Date(now).toISOString(),
    space: id,
    version: "0.3.0",
    os: "linux",
    arch: "x86_64",
    props,
    ...more,
  });
  is.runs = (n) => Array.from({ length: n }, () => is.event("run_daily", { run: uuid(), outcome: "completed" }));
  return is;
}

async function registered(id) {
  const is = await space(id);
  assert.deepEqual(await is.register(), [200, {}]);
  return is;
}

const values = (answer, events) => events.map((event) => answer.results[event.id]);

test("only what the contract names goes on, and nothing of the rest is kept or said", async () => {
  const one = await registered();
  const good = one.event("task_created", { surface: "local", goal: uuid(), task: uuid() });
  const day = one.event("space_daily", { runs: { "codex.completed": 2 }, sessions: { claude: 1 }, usage: "partial" });
  const update = one.event("update_completed", { from: "0.2.0" });
  const secret = "PRIVATE-TEXT";
  const bad = [
    one.event("task_created", { title: secret }),
    one.event("task_created", { task: secret }),
    one.event("task_created", {}, { path: secret }),
    one.event(secret),
    one.event("constructor"),
    one.event("run_daily", { attempts: -1 }),
    one.event("run_daily", { attempts: 1.5 }),
    one.event("space_daily", { sessions: { [secret]: 1 } }),
    one.event("space_daily", { runs: { "codex.completed.more": 1 } }),
    one.event("space_created", { surface: "local" }),
    one.event("space_created", {}, { space: uuid() }),
    one.event("space_created", {}, { at: new Date(now - 91 * DAY).toISOString() }),
    one.event("space_created", {}, { at: new Date(now + 2 * DAY).toISOString() }),
    one.event("space_created", {}, { v: 2 }),
  ];
  const worse = [null, 1, [], { id: secret }];
  const [status, answer] = await one.send([...bad, good, day, update, ...worse, good]);
  assert.equal(status, 200);
  assert.deepEqual(values(answer, bad), bad.map(() => "refused"));
  assert.deepEqual(values(answer, [good, day, update]), ["taken", "taken", "taken"]);
  assert.equal(Object.keys(answer.results).length, bad.length + 3);
  assert.equal(sent.length, 1);
  assert.deepEqual(sent[0].batch.map((event) => event.uuid), [good.id, day.id, update.id]);
  assert.deepEqual(sent[0].batch[1].properties.runs, day.props.runs);
  assert.equal(sent[0].batch[2].properties.from, "0.2.0");

  const all = JSON.stringify([answer, sent, ...["registrations", "budget", "counts"].map((t) => env.DB.all(`SELECT * FROM ${t}`))]);
  assert.ok(!all.includes(secret));
  assert.ok(!all.includes(one.id));
  assert.ok(!all.includes("192.0.2.1"));
  assert.deepEqual(env.DB.all("SELECT what,events FROM counts").map((row) => ({ ...row })), [
    { what: "invalid", events: bad.length + worse.length },
  ]);
});

test("numbers at the analysis do not lead back, or from one Space or kind to another", async () => {
  const [one, two] = [await registered(), await registered()];
  const same = uuid();
  const props = { surface: "local", relation: "goal", task: same, from: same };
  await one.send([one.event("work_relationship_changed", props), one.event("goal_created", { goal: same })]);
  await two.send([two.event("goal_created", { goal: same })]);
  const [[changed, goal], [other]] = sent.map((request) => request.batch);
  assert.equal(changed.distinct_id, goal.distinct_id);
  assert.notEqual(changed.distinct_id, other.distinct_id);
  // The goal that a Task leaves is the one that was created.
  assert.equal(changed.properties.from, goal.properties.goal);
  assert.equal(new Set([same, changed.properties.task, goal.properties.goal, other.properties.goal]).size, 4);
  assert.match(goal.distinct_id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/);

  assert.deepEqual(goal.options, { process_person_profile: false, disable_skew_correction: true });
  assert.equal(goal.properties.$geoip_disable, true);
  assert.equal(goal.properties.version, "0.3.0");
  assert.deepEqual(Object.keys(sent[0].headers).filter((name) => !name.startsWith("posthog-")), [
    "authorization",
    "content-type",
    "user-agent",
  ]);
});

test("a request counts once, only while it is new, and only from who signed it", async () => {
  const one = await registered();
  const request = await one.request([one.event("space_created")]);
  assert.equal((await post("/v1/events", request))[0], 200);
  assert.deepEqual(await post("/v1/events", request), [409, { error: "batch", last: 1 }]);
  one.batch = 0;
  assert.deepEqual(await one.send([one.event("space_created")]), [409, { error: "batch", last: 1 }]);

  const late = await one.request([one.event("space_created")]);
  set(now + 6 * 60_000);
  assert.deepEqual(await post("/v1/events", late), [400, { error: "clock", now_ms: now }]);
  assert.equal((await one.send([], { at_ms: undefined }))[1].error, "clock");

  const real = await one.request([one.event("space_created")]);
  const two = await signer();
  const no = [400, { error: "request" }];
  assert.deepEqual(await post("/v1/events", { ...real, key: two.key }), no);
  assert.deepEqual(await post("/v1/events", { ...real, body: real.body.replace("0.3.0", "0.3.1") }), no);
  assert.deepEqual(await post("/v1/register", real), no);
  const other = await one.sign("sei-telemetry-events-v1", { v: 1, at_ms: now, space: one.id, after: [] });
  assert.deepEqual(await post("/v1/register", other), no);
  assert.deepEqual(await post("/v1/events", "{"), no);
  assert.deepEqual(await post("/v1/events", "[".repeat(300_000)), no);
  assert.deepEqual(await post("/v1/events", { key: "zz".repeat(32), body: "{}", signature: "0".repeat(128) }), no);
  assert.equal((await one.send(one.runs(51)))[1].error, "request");
  assert.equal((await post("/elsewhere", real))[0], 404);
  assert.equal(sent.length, 1);

  const stranger = await space();
  assert.deepEqual(await stranger.send([]), [401, { error: "unknown" }]);
});

test("a number goes on only with keys that lead to the next, and never after it was stopped", async () => {
  const one = await registered();
  assert.deepEqual(await one.register(), [200, {}]);
  await one.send([one.event("space_created")]);

  const [next, last, thief] = [await space(one.id), await space(one.id), await space(one.id)];
  const link = (from, to, id = one.id) => from.sign("sei-telemetry-goes-on-v1", { space: id, to: to.key });
  const number = [409, { error: "number" }];
  assert.deepEqual(await thief.register(), number);
  assert.deepEqual(await thief.register([await link(thief, thief)]), number);
  assert.deepEqual(await thief.register([await link(one, next)]), number);
  assert.deepEqual(await thief.register([await link(one, thief, uuid())]), number);
  // Two moves happened before it could ask.
  const both = [await link(one, next), await link(next, last)];
  assert.deepEqual(await last.register(both), [200, {}]);
  assert.deepEqual(await last.register(both), [200, {}]);
  assert.deepEqual(await one.send([]), [401, { error: "unknown" }]);
  // What was handed over once is not handed over to somebody else.
  assert.deepEqual(await thief.register([await link(one, thief)]), number);
  await last.send([last.event("recovery_completed")]);
  assert.equal(sent[0].batch[0].distinct_id, sent[1].batch[0].distinct_id);
  // The key of one Space is not that of another.
  assert.deepEqual(await (await space(uuid(), last)).register(), number);

  await env.DB.prepare("UPDATE registrations SET revoked_at='2027-01-10'").run();
  const revoked = [403, { error: "revoked" }];
  assert.deepEqual(await last.register(), revoked);
  assert.deepEqual(await last.send([]), revoked);
  assert.deepEqual(await next.register([await link(last, next)]), revoked);
  assert.deepEqual(await (await space(uuid(), last)).register(), revoked);
});

test("limits are for one line and one Space, and leave the others alone", async () => {
  const keys = { REGISTER: [], EVENTS: [] };
  let full = false;
  for (const name of Object.keys(keys)) {
    env[name] = { limit: async ({ key }) => (keys[name].push(key), { success: !full }) };
  }
  const one = await space();
  const register = async () => one.sign("sei-telemetry-register-v1", { v: 1, at_ms: now, space: one.id, after: [] });
  await post("/v1/register", await register(), { "cf-connecting-ip": "2001:db8:1:2:aaaa::1" });
  await post("/v1/register", await register(), { "cf-connecting-ip": "2001:db8:1:2:bbbb::1" });
  await one.send([]);
  assert.deepEqual(keys, { REGISTER: ["2001:db8:1:2", "2001:db8:1:2"], EVENTS: [one.key] });
  full = true;
  const often = [429, { error: "often", retry_after: 60 }];
  assert.deepEqual(await one.register(), often);
  assert.deepEqual(await one.send([one.event("space_created")]), often);
  assert.equal(sent.length, 0);
});

test("without its database it takes nothing, and nothing goes on", async () => {
  const one = await registered();
  const { prepare } = env.DB;
  const away = [503, { error: "away", retry_after: 300 }];
  env.DB.prepare = () => {
    throw new Error("D1_ERROR");
  };
  assert.deepEqual(await one.register(), away);
  assert.deepEqual(await one.send([one.event("space_created")]), away);
  // It goes away between the registration and the budget.
  env.DB.prepare = (sql) => (sql.includes("budget") ? env.DB.none() : prepare(sql));
  assert.deepEqual(await one.send([one.event("space_created")]), away);
  assert.equal(sent.length, 0);
});

test("each event has its own answer from the analysis", async () => {
  const one = await registered();
  const events = Array.from({ length: 6 }, () => one.event("space_created"));
  const [ok, warning, drop, retry, silent, unheard] = events;
  says = () =>
    Response.json({
      results: {
        [ok.id]: { result: "ok" },
        [warning.id]: { result: "warning", details: "person_processing_disabled" },
        [drop.id]: { result: "drop", details: "event_too_big" },
        [retry.id]: { result: "retry", details: "not_persisted" },
        [unheard.id]: { result: "something_new" },
      },
    });
  const [, answer] = await one.send(events);
  assert.deepEqual(values(answer, events), ["taken", "taken", "refused", undefined, undefined, "taken"]);
  assert.equal(answer.retry_after, 300);
  assert.equal(env.DB.all("SELECT used FROM budget")[0].used, 4);
  assert.equal(silent.id in answer.results, false);

  // It comes again as it was, with the time at which it happened.
  says = (batch) => Response.json({ results: { [batch[0].uuid]: { result: "ok" } } });
  set(now + 3 * DAY);
  assert.deepEqual(values((await one.send([retry]))[1], [retry]), ["taken"]);
  const again = sent[1].batch[0];
  assert.deepEqual([again.uuid, again.timestamp], [retry.id, retry.at]);
  assert.equal("historical_migration" in sent[1].rest, false);
});

test("what the analysis did not take waits, and costs nothing unless it may have arrived", async () => {
  const one = await registered();
  const used = () => env.DB.all("SELECT used,runs FROM budget").map((row) => [row.used, row.runs])[0];
  const event = () => [one.event("space_created"), ...one.runs(2)];
  says = () => new Response("busy", { status: 429, headers: { "retry-after": "120" } });
  assert.deepEqual((await one.send(event()))[1], { results: {}, retry_after: 120 });
  says = () => new Response("<html>", { status: 503 });
  assert.deepEqual((await one.send(event()))[1], { results: {}, retry_after: 300 });
  says = () => new Response("<html>", { status: 200 });
  assert.deepEqual((await one.send(event()))[1], { results: {}, retry_after: 300 });
  says = () => new Response("", { status: 302, headers: { location: "https://elsewhere" } });
  assert.deepEqual((await one.send(event()))[1], { results: {}, retry_after: 300 });
  assert.deepEqual(used(), [0, 0]);
  says = () => {
    throw new TypeError("connection lost");
  };
  assert.deepEqual((await one.send(event()))[1], { results: {}, retry_after: 300 });
  assert.deepEqual(used(), [3, 2]);
});

test("runs wait for room, and what people did goes first", async () => {
  // A period of 31 days for 310 events, of which runs can have 155: 5 more on each day.
  env.MONTH_EVENTS = "310";
  set(Date.UTC(2027, 0, 1, 12));
  const one = await registered();
  const person = one.event("space_created");
  const runs = one.runs(6);
  const [, answer] = await one.send([...runs, person]);
  assert.deepEqual(values(answer, [...runs, person]), [...runs.map(() => "later"), "taken"]);
  // Tomorrow, but not all at the same moment.
  assert.ok(answer.until_ms >= Date.UTC(2027, 0, 2) && answer.until_ms < Date.UTC(2027, 0, 2, 6));
  assert.deepEqual(sent.map((request) => request.batch.length), [1]);
  set(Date.UTC(2027, 0, 2, 6));
  assert.deepEqual(values((await one.send(runs))[1], runs), runs.map(() => "taken"));

  // The share of runs is used up: they wait for the next period, and people go on.
  set(Date.UTC(2027, 0, 31, 12));
  for (const n of [50, 50, 49]) {
    const some = one.runs(n);
    assert.ok(values((await one.send(some))[1], some).every((is) => is === "taken"));
  }
  const over = one.runs(1);
  const [, waits] = await one.send(over);
  assert.deepEqual(values(waits, over), ["later"]);
  assert.ok(waits.until_ms >= Date.UTC(2027, 1, 1) && waits.until_ms < Date.UTC(2027, 1, 1, 6));
  const people = (n) => Array.from({ length: n }, () => one.event("space_created"));
  for (const n of [50, 50, 50]) {
    const some = people(n);
    assert.ok(values((await one.send(some))[1], some).every((is) => is === "taken"));
  }

  // All of it is used up: nothing goes on, and what people did cannot wait.
  const before = sent.length;
  const [some, run] = [people(5), one.runs(1)];
  const [, none] = await one.send([...some, ...run]);
  assert.deepEqual(values(none, [...some, ...run]), [...some.map(() => "refused"), "later"]);
  assert.equal(sent.length, before);
  const counts = env.DB.all("SELECT what,events FROM counts WHERE day=(SELECT max(day) FROM counts) ORDER BY what");
  assert.deepEqual(counts.map((row) => [row.what, row.events]), [["later", 2], ["over_budget", 5]]);

  // The next period has room again, for the same run with its old time.
  set(Date.UTC(2027, 1, 1, 6));
  assert.deepEqual(values((await one.send(run))[1], run), ["taken"]);
  assert.equal(sent.at(-1).batch[0].timestamp, run[0].at);
});

test("three periods of runs that waited come in part by part, and what is too old does not", async () => {
  env.MONTH_EVENTS = "310";
  set(Date.UTC(2027, 0, 1, 1));
  const one = await registered();
  let waiting = [];
  let taken = 0;
  for (let day = 0; day < 180; day++) {
    set(Date.UTC(2027, 0, 1 + day, 12));
    // Twice of what there is room for, and then nothing new.
    if (day < 90) waiting.push(...one.runs(10));
    const before = taken;
    waiting = waiting.filter((run) => Date.parse(run.at) >= now - 90 * DAY);
    for (let from = 0; from < waiting.length; from += 5) {
      const some = waiting.slice(from, from + 5);
      const [, answer] = await one.send(some);
      const is = values(answer, some);
      if (is[0] === "later") break;
      assert.ok(is.every((result) => result === "taken"));
      taken += some.length;
      some.forEach((run) => (run.gone = true));
    }
    waiting = waiting.filter((run) => !run.gone);
    assert.ok(taken - before <= 15, `${taken - before} on day ${day}`);
  }
  assert.deepEqual([waiting.length, taken > 800, taken <= 900], [0, true, true]);
  const old = one.event("run_daily", {}, { at: new Date(now - 90 * DAY - 1).toISOString() });
  assert.deepEqual(values((await one.send([old]))[1], [old]), ["refused"]);
});

test("once the analysis is full, nothing goes there until its next period", async () => {
  const one = await registered();
  const say = {
    402: () => new Response("", { status: 402 }),
    drop: (batch) =>
      Response.json({ results: Object.fromEntries(batch.map((e) => [e.uuid, { result: "drop", details: "events_over_quota" }])) }),
  };
  for (const [at, how] of [402, "drop"].entries()) {
    set(Date.UTC(2027, at, 10));
    says = say[how];
    const [event, next, run] = [one.event("space_created"), one.event("space_created"), ...one.runs(1)];
    assert.deepEqual(values((await one.send([event]))[1], [event]), ["refused"]);
    const before = sent.length;
    const [, answer] = await one.send([next, run]);
    assert.deepEqual(values(answer, [next, run]), ["refused", "later"]);
    assert.ok(answer.until_ms >= Date.UTC(2027, at + 1, 1));
    assert.equal(sent.length, before);
  }
});

test("who sent nothing for two years is forgotten", async () => {
  const [one, two] = [await registered(), await registered()];
  set(now + 700 * DAY);
  await two.send([]);
  set(now + 31 * DAY);
  await service.scheduled({}, env);
  assert.equal(env.DB.all("SELECT * FROM registrations").length, 1);
  assert.deepEqual(await one.send([]), [401, { error: "unknown" }]);
  assert.equal((await two.send([]))[0], 200);
});
