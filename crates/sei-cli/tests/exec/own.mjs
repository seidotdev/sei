// A real browser at the page that `sei web` serves, and one at another website.
import assert from "node:assert/strict";
import { browse, site } from "./browser.mjs";

const { driver, link, port } = JSON.parse(process.argv[2]);
const own = `http://127.0.0.1:${port}`;
const byName = `http://localhost:${port}`;

const other = `
const joins = (host) => new Promise((done) => {
  const relay = new WebSocket("ws://" + host + ":${port}/relay", "iroh-relay-v3");
  relay.onopen = () => done(true);
  relay.onerror = () => done(false);
});
const reads = (host) => fetch("http://" + host + ":${port}/ping").then(() => true, () => false);
const all = ["127.0.0.1", "localhost"].flatMap((host) => [joins(host), reads(host)]);
document.title = JSON.stringify({ got: await Promise.all(all) });`;
const files = {
  "/": ["text/html", '<script type="module" src="/other.js"></script>'],
  "/other.js": ["text/javascript", other],
};
const { home, close } = await site(files, "script-src 'self'");

await browse(driver, async ({ tab, told }) => {
  const done = async (url) => {
    const now = await told(await tab(url), (now) => now.device);
    assert(!now.failed, now.failed);
    // The SDK first tries it without a policy for its worker, in case there is no need for one.
    assert.deepEqual(now.broke.filter((what) => what !== "require-trusted-types-for"), []);
    assert(now.joins, "a page of its own can open what others cannot");
    return now;
  };
  assert(link.startsWith(`${own}/#pair=`), "the link opens this page and no other");
  // Under both names it is the same page, so the browser is paired once.
  const first = await done(link.replace(own, byName));
  assert.equal(first.at, `${own}/`);
  for (const url of [own, byName]) assert.equal((await done(url)).device, first.device);

  const { got } = await told(await tab(home), (now) => now.got);
  assert.deepEqual(got, [false, false, false, false], "another website got through");
  console.log(JSON.stringify(first));
});
close();
