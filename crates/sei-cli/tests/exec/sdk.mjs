// The web package against a real daemon, over a network that fails. Prints what it saw as JSON.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import net from "node:net";
import { fileURLToPath } from "node:url";
import { SeiClient, load, newKey, pair } from "@sei_dev/sdk";

const [link, session] = process.argv.slice(2);
await load(await readFile(fileURLToPath(import.meta.resolve("@sei_dev/sdk/core.wasm"))));

await assert.rejects(pair("nothing"), { code: "INVALID_PARAMS", passes: false });
const paired = await pair(link, { label: "page" });
await assert.rejects(pair(link, { label: "page" }), { name: "SeiError" });

// A way there that can fail.
const straight = JSON.parse(paired).direct[0];
const to = new URL(straight);
let mode = "pass";
const open = new Set();
const way = net.createServer((near) => {
  const far = net.connect(to.port, to.hostname);
  open.add(near);
  const end = () => (near.destroy(), far.destroy(), open.delete(near));
  near.on("data", (data) => far.write(data)).on("close", end).on("error", end);
  far.on("data", (data) => (mode === "pass" ? near.write(data) : end()));
  far.on("close", end).on("error", end);
});
await new Promise((listens) => way.listen(0, "127.0.0.1", listens));
const detour = JSON.stringify({
  ...JSON.parse(paired),
  direct: [`ws://127.0.0.1:${way.address().port}`],
});

// The Space says where it really is, so only the first connection goes that way.
let kept;
const client = new SeiClient(detour, { changed: (known) => (kept = known) });
assert.deepEqual((await client.call("agent.queue_list", { target: session })).items, []);
assert.equal(JSON.parse(kept).direct[0], straight);

// What an AG-UI client gets to send its runs with.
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
const refused = await run("query", "tools.list");
assert.equal(refused.status, 403);
assert.equal((await refused.json()).error.code, "SCOPE_FORBIDDEN");
// A connection whose answer was read to its end carries the next request, and no other does.
const opened = [];
const Socket = globalThis.WebSocket;
globalThis.WebSocket = class extends Socket {
  constructor(url) {
    super(url);
    opened.push(url);
  }
};
for (let i = 0; i < 5; i++) assert.equal((await run("query", "project.list")).status, 200);
const before = opened.length;
for (let i = 0; i < 5; i++) await (await run("query", "project.list")).text();
assert(opened.length - before <= 1, `${opened.length - before} more`);
const answers = await Promise.all([1, 2, 3].map(() => run("query", "project.list")));
for (const answer of answers) assert.match(await answer.text(), /RUN_FINISHED/);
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

const all = [];
let live = "";
let cut;
for await (const seen of new SeiClient(detour).follow(session)) {
  if (seen.type === "event") all.push(seen.event.id);
  if (seen.type === "text") live = seen.replace ? seen.text : live + seen.text;
  if (seen.type === "settled") assert.equal(seen.status, "idle");
  if (seen.type === "caught_up" && cut) await client.call("session.stop", { session_id: session });
  if (!cut && live.includes("Applying migration 3")) {
    cut = { cursor: seen.cursor, shown: all.length };
    // The Space takes the message, and its answer never comes.
    mode = "lose";
    await client.call(
      "agent.send",
      { target: session, content: "then test it" },
      { key: newKey() },
    );
    for (const near of open) near.destroy();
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

await assert.rejects(client.call("project.add"), { code: "SCOPE_FORBIDDEN", passes: false });
await client.close();
way.close();
console.log(JSON.stringify(all));
