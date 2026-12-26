// Stands in for the page that `sei web` serves. It tells in its title what it can do there.
import { SeiClient, pair } from "/sdk/index.js";

// It ends with the name of the browser.
const label = navigator.userAgent.slice(-40);
const broke = [];
addEventListener("securitypolicyviolation", (e) => broke.push(e.effectiveDirective));
const tell = (what) => (document.title = JSON.stringify(what));
try {
  if (location.hash) {
    localStorage.known = await pair(location.href, { label });
    history.replaceState(null, "", "/");
  }
  const sei = new SeiClient(localStorage.known, { changed: (known) => (localStorage.known = known) });
  const { devices } = await sei.call("device.list");
  const relay = new WebSocket(`ws://${location.host}/relay`, "iroh-relay-v3");
  const joins = await new Promise((done) => {
    relay.onopen = () => done(true);
    relay.onerror = () => done(false);
  });
  relay.close();
  const { id: device } = devices.find((device) => device.label === label);
  tell({ device, joins, broke, at: location.href });
} catch (e) {
  tell({ failed: String(e.stack) + broke });
}
