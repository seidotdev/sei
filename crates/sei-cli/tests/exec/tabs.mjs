// Two tabs of a real browser that use a Space at the same time, through a relay. Prints as JSON which
// device they were.
import assert from "node:assert/strict";
import net from "node:net";
import { browse, site, sleep } from "./browser.mjs";

const { driver, link, session, relay, way } = JSON.parse(process.argv[2]);

// All that the relay passes on to the browser goes through here.
const passed = [];
const to = new URL(relay);
const tap = net.createServer((near) => {
  const far = net.connect(to.port, to.hostname);
  const end = () => (near.destroy(), far.destroy());
  near.on("data", (data) => far.write(data)).on("close", end).on("error", end);
  far.on("data", (data) => (passed.push(data), near.write(data))).on("close", end).on("error", end);
});
await new Promise((listens) => tap.listen(new URL(way).port, "127.0.0.1", listens));

// What each tab does, and tells in its title.
const page = `
if (location.hash === "#old") delete globalThis.SharedWorker;
const { SeiClient, pair } = await import("/node_modules/@sei_dev/sdk/index.js");
const tell = (what) => (document.title = JSON.stringify(what));
const ask = { threadId: "system:page", runId: "r", messages: [],
  forwardedProps: { sei: { version: "1.0", kind: "observe", operation: "feed.watch" } } };
try {
  const link = new URLSearchParams(location.search).get("link");
  if (link) localStorage.known = await pair(link, { label: "${driver}" });
  const sei = new SeiClient(localStorage.known, { changed: (known) => (localStorage.known = known) });
  const feed = await sei.fetch("/ag-ui", { method: "POST", body: JSON.stringify(ask),
    headers: { "content-type": "application/json" } });
  let watching = true;
  feed.text().finally(() => (watching = false));
  let read = "";
  (async () => {
    for await (const seen of sei.follow("${session}")) if (seen.type === "text") read += seen.text;
  })();
  for (let answers = 1; ; answers++) {
    const { devices } = await sei.call("device.list");
    const device = devices.find((device) => device.label === "${driver}").endpoint_id;
    tell({ answers, watching, device, read: read.includes("Applying migration") });
    await new Promise((done) => setTimeout(done, 100));
  }
} catch (e) {
  tell({ failed: e.details?.reason ?? String(e.stack) });
}`;
const files = {
  "/": ["text/html", '<script type="module" src="/page.js"></script>'],
  "/page.js": ["text/javascript", page],
};
// As strict as it can be.
const policy = [
  "default-src 'none'",
  "script-src 'self' 'wasm-unsafe-eval'",
  "worker-src 'self'",
  `connect-src 'self' ${way} ${way.replace("http", "ws")}`,
  "require-trusted-types-for 'script'",
].join("; ");
const { home, close: over } = await site(files, policy);

await browse(driver, async ({ tab, told, close }) => {
  /** It gets answers, and did not lose what it watches. */
  const goes = async (handle) => {
    const { answers } = await told(handle, (now) => now.answers);
    const now = await told(handle, (now) => now.answers > answers + 3 && now.read);
    assert(now.watching, JSON.stringify(now));
    return now;
  };
  const query = `?link=${encodeURIComponent(link)}`;
  const old = await told(await tab(`${home}${query}#old`), () => false);
  assert.equal(old.failed, "browser", "it cannot share, so it uses nothing");
  const first = await tab(home + query);
  const { device } = await goes(first);
  const second = await tab(home);
  assert.equal((await goes(second)).device, device);
  await goes(first);
  await goes(second);
  await close(first);
  await goes(second);
  // One that uses no Space keeps the worker there, which has to notice that nobody else does.
  await told(await tab(`${home}?link=nothing`), () => false);
  await close(second);
  await sleep(2000);
  await goes(await tab(home));
  // The tabs read it, and the relay cannot.
  const seen = Buffer.concat(passed).toString("latin1");
  assert(seen.includes("101 Switching Protocols") && !seen.includes("Applying"));
  console.log(JSON.stringify({ device }));
});
over();
tap.close();
