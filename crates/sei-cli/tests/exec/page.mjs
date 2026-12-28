// The web package against a real daemon, over a network that fails. Prints what it saw as JSON.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import net from "node:net";
import { fileURLToPath } from "node:url";
import { SeiClient, load, moved, newKey, pair } from "@sei_dev/sdk";

const { session, links, address, relay, way, relays } = JSON.parse(process.argv[2]);
await load(await readFile(fileURLToPath(import.meta.resolve("@sei_dev/sdk/core.wasm"))));

// What each stream is for.
const { Way } = await import(new URL("core.js", import.meta.resolve("@sei_dev/sdk/core.wasm")));
const kinds = [];
const opens = Way.prototype.open;
Way.prototype.open = function (kind, ...more) {
  kinds.push(kind);
  return opens.call(this, kind, ...more);
};

// What the page connects to.
const opened = [];
const made = [];
// While only one device is in use here, it must never be at a relay twice: that would leave one of
// them without a word.
let one = false;
let twice = false;
globalThis.WebSocket = class extends WebSocket {
  constructor(...args) {
    twice ||= one && made.some((earlier) => earlier.readyState < WebSocket.CLOSING);
    super(...args);
    opened.push(String(args[0]));
    made.push(this);
  }
};
const { fetch } = globalThis;
globalThis.fetch = (what, ...more) => (opened.push(String(what.url ?? what)), fetch(what, ...more));

// The way to the relay, which can fail.
let mode = "pass";
const open = new Set();
const to = new URL(relay);
const wire = net.createServer((near) => {
  if (mode === "down") return near.destroy();
  const far = net.connect(to.port, to.hostname);
  open.add(near);
  const end = () => (near.destroy(), far.destroy(), open.delete(near));
  near.on("data", (data) => far.write(data)).on("close", end).on("error", end);
  far.on("data", (data) => mode === "pass" && near.write(data)).on("close", end).on("error", end);
});
await new Promise((listens) => wire.listen(new URL(way).port, "127.0.0.1", listens));

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));
let slept = 0;
const clock = performance.now.bind(performance);
performance.now = () => clock() + slept;

/** From now on nothing arrives here. Then the computer sleeps, for longer than a connection lasts. */
async function lose() {
  mode = "deaf";
  await sleep(1000);
  mode = "down";
  for (const near of open) near.destroy();
  slept += 60_000;
  await sleep(2000);
  mode = "pass";
}

/** The link with something else in it. */
const read = (link) => JSON.parse(Buffer.from(link.split("#pair=")[1], "base64url"));
function changed(link, change) {
  const text = JSON.stringify({ ...read(link), ...change });
  return `https://app.sei.dev/#pair=${Buffer.from(text).toString("base64url")}`;
}

async function refused(promise, code, passes, reason) {
  await assert.rejects(promise, (e) => {
    assert.equal(e.name, "SeiError", e.stack);
    assert.deepEqual([e.code, e.passes, e.details?.reason], [code, passes, reason], e.message);
    return true;
  });
}

// ---- What can go wrong is told apart ----

const [link] = links;
await refused(pair("nothing"), "INVALID_PARAMS", false);
const nowhere = changed(link, { relay_url: undefined, grant: undefined });
await refused(pair(nowhere), "HOST_UNREACHABLE", false, "no_relay");
assert.deepEqual(opened, [], "it asks no relay that nobody named");
const through = (relay_url, ...other_relays) =>
  pair(changed(link, { relay_url, other_relays }));
await Promise.all([
  refused(through(relays.expired), "HOST_UNREACHABLE", false, "link_expired"),
  refused(through(relays.offline), "HOST_UNREACHABLE", true, "space_offline"),
  refused(through(relays.closed), "HOST_UNREACHABLE", false, "relay_refused"),
  // Of two relays, what one decided tells more, and is not got around.
  refused(through(relays.offline, relays.expired), "HOST_UNREACHABLE", false, "link_expired"),
  refused(through(relays.share, relays.expired), "HOST_UNREACHABLE", false, "link_expired"),
  refused(through(relays.closed, relays.expired), "HOST_UNREACHABLE", false, "relay_refused"),
  refused(through(relays.offline, relays.empty), "HOST_UNREACHABLE", true, "space_offline"),
  // It lets the page in, and the Space is not there.
  refused(through(relays.empty), "HOST_UNREACHABLE", true, "space_offline"),
  refused(through("http://127.0.0.1:1"), "HOST_UNREACHABLE", true, "relay_unreachable"),
  refused(pair(changed(link, { token: "0".repeat(64) })), "UNAUTHORIZED", false),
]);

// ---- Pair, and come with what the Space gave this device alone ----

const paired = await pair(link, { label: "page" });
await refused(pair(link), "UNAUTHORIZED", false);
const { grant, ...without } = JSON.parse(paired);
assert(grant && !without.provisional);
// What the version before this one kept.
const old = new SeiClient(JSON.stringify({ ...without, endpoint: undefined }));
await assert.rejects(old.call("device.list"), { code: "INVALID_PARAMS", message: /paired once more/ });
// As after an address link.
const provisional = read(links[1]).grant;
let kept;
const client = new SeiClient(JSON.stringify({ ...without, provisional }), {
  changed: (known) => (kept = known),
});
one = true;
const early = made.length;
assert.deepEqual((await client.call("agent.queue_list", { target: session })).items, []);
assert.equal(JSON.parse(kept).grant, grant);
assert.equal(made.length, early + 2, "it did not come again with what the Space gave it");
const { devices } = await client.call("device.list");
const { endpoint_id: device } = devices.find((device) => device.label === "page");

// ---- What an AG-UI client gets to send its runs with ----

const about = await client.fetch("/ag-ui/capabilities");
assert.equal(about.status, 200);
assert((await about.json()).custom.sei.query.includes("project.list"));
const run = (kind, operation, options) =>
  client.fetch("https://any.example/ag-ui", {
    method: "POST",
    headers: { "Content-Type": "application/json", Accept: "text/event-stream" },
    body: JSON.stringify({
      threadId: "system:page",
      runId: "r",
      messages: [],
      forwardedProps: { sei: { version: "1.0", kind, operation } },
    }),
    ...options,
  });
const listed = await run("query", "project.list");
assert.equal(listed.headers.get("content-type"), "text/event-stream");
assert.match(await listed.text(), /^data: \{"type":"RUN_STARTED"[^]*"RUN_FINISHED"[^]*\n\n$/);
const forbidden = await run("query", "tools.list");
assert.equal(forbidden.status, 403);
assert.equal((await forbidden.json()).error.code, "SCOPE_FORBIDDEN");
// What ends at once goes before what is only watched, and to stop something goes first.
for (const [kind, operation, first] of [
  ["command", "session.stop", 0],
  ["query", "project.list", 0],
  ["observe", "surface.follow", 1],
  ["observe", "nothing", 2],
]) {
  await (await run(kind, operation)).text();
  assert.equal(kinds.at(-1), first, operation);
}
// All of it goes over the one connection, also what is asked at the same time or by another client.
const before = made.length;
const answers = await Promise.all(Array.from({ length: 20 }, () => run("query", "project.list")));
for (const answer of answers) assert.match(await answer.text(), /RUN_FINISHED/);
const other = new SeiClient(kept);
assert((await other.call("device.list")).devices.length);
await other.close();
assert.equal(made.length, before);
const stop = new AbortController();
const watching = (await run("observe", "feed.watch", { signal: stop.signal })).body.getReader();
assert(!(await watching.read()).done);
stop.abort();
await assert.rejects(
  async () => {
    while (!(await watching.read()).done);
  },
  { name: "AbortError" },
);
await assert.rejects(run("query", "project.list", { signal: stop.signal }), { name: "AbortError" });

// ---- Follow a Session while the network fails ----

const all = [];
let live = "";
let cut;
for await (const seen of new SeiClient(kept).follow(session)) {
  if (seen.type === "event") all.push(seen.event.id);
  if (seen.type === "text") live = seen.replace ? seen.text : live + seen.text;
  if (seen.type === "settled") assert.equal(seen.status, "idle");
  if (seen.type === "caught_up" && cut) await client.call("session.stop", { session_id: session });
  if (!cut && live.includes("Applying migration 3")) {
    cut = { cursor: seen.cursor, shown: all.length };
    // The Space takes the message, and its answer never comes.
    const back = lose();
    const content = { target: session, content: "then test it" };
    await client.call("agent.send", content, { key: newKey() });
    assert.equal(mode, "pass", "it was answered before anything was lost");
    await back;
  }
}
assert(cut);

// Somebody else goes on from there.
const rest = [];
for await (const seen of new SeiClient(kept).follow(session, { cursor: cut.cursor })) {
  if (seen.type === "event") rest.push(seen.event.id);
}
assert(rest.length);
assert.deepEqual(rest, all.slice(cut.shown));

await refused(client.call("project.add"), "SCOPE_FORBIDDEN", false);

// ---- A device that is shut out, or whose Space went elsewhere ----

assert(!twice, "one device had two connections at once");
one = false;
const lost = new SeiClient(await pair(links[1], { label: "lost" }));
const { devices: now } = await client.call("device.list");
const out = now.find((device) => device.label === "lost");
const held = lost.fetch("/ag-ui", {
  method: "POST",
  headers: { "content-type": "application/json" },
  body: JSON.stringify({
    threadId: "system:page",
    runId: "r",
    messages: [],
    forwardedProps: { sei: { version: "1.0", kind: "observe", operation: "feed.watch" } },
  }),
});
const ends = refused((await held).text(), "DEVICE_REVOKED", false);
const began = performance.now();
await client.call("device.revoke", { device_id: out.id });
await ends;
assert(performance.now() - began < 1000, "it went on for longer than a second");
await refused(lost.call("session.list"), "DEVICE_REVOKED", false);
assert((await client.call("session.list")).length, "the others go on");

// The page was away while the Space went to another relay, so all it has is an address link.
await client.close();
const stale = JSON.stringify({ ...JSON.parse(kept), relay_url: relays.empty, grant: undefined });
await assert.rejects(moved(stale, "nothing"), { code: "INVALID_PARAMS" });
const again = new SeiClient(await moved(stale, address), { changed: (known) => (kept = known) });
assert((await again.call("session.list")).length);
assert.equal(JSON.parse(kept).grant, grant);
await again.close();

const named = [way, ...Object.values(relays), "http://127.0.0.1:1"];
const elsewhere = opened.filter((url) => !named.includes(new URL(url).origin.replace("ws", "http")));
assert.deepEqual(elsewhere, [], "it asks no relay that nobody named");

wire.close();
console.log(JSON.stringify({ events: all, device }));
