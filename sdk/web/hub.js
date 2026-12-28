// The connections of this browser to Spaces. All tabs share them, in a worker: a relay serves only
// the newest connection of a device, and does not tell the one before.
import init, { Way } from "./core.js";

/** By the device's key. */
const spaces = new Map();
let loading;

/** Where a device looks for its Space, and what it shows there. */
export function place(known) {
  const { endpoint, relay_url, other_relays, grant, provisional } = JSON.parse(known);
  return JSON.stringify([endpoint, relay_url, other_relays, grant ?? provisional]);
}

/**
 * The connection for what is `known`. One that works is used by those too who know an older place,
 * unless that is another host. `anew` is for somebody who has just learned a newer one from it: what
 * a device shows a relay is only read when a connection begins.
 */
function reach(known, anew) {
  const { device_key, endpoint } = JSON.parse(known);
  const at = place(known);
  const before = spaces.get(device_key);
  if (before && !before.ended && before.endpoint === endpoint && !(anew && before.at !== at)) {
    return before;
  }
  const now = { at, endpoint, streams: 0, ended: undefined };
  now.way = (async () => {
    await loading;
    await before?.end();
    return Way.dial(known);
  })();
  const none = () => {};
  now.end = () => (now.ended ??= now.way.then((way) => way.close(), none));
  now.way.then((way) => way.closed(), none).then(now.end);
  spaces.set(device_key, now);
  return now;
}

/**
 * Open a stream to the Space. `port` takes the bytes to send, and `null` to end it. It gives those
 * that arrive, and then why nothing more comes, as text. While it is open, `ends` has what ends it.
 */
export function open({ known, anew, kind, port }, ends = new Set()) {
  const space = reach(known, anew);
  space.streams++;
  const early = [];
  let stream;
  let over = false;
  const end = () => {
    if (over) return;
    over = true;
    ends.delete(end);
    stream?.free();
    port.close();
    // Somebody else may want to be this device next, such as another program in Node.
    if (!--space.streams) space.end();
  };
  ends.add(end);
  port.onmessage = ({ data }) => {
    if (!data) end();
    else if (stream) stream.send(data);
    else early.push(data);
  };
  space.way.then(
    (way) => {
      if (over) return;
      stream = way.open(kind, (told) => port.postMessage(told));
      for (const bytes of early) stream.send(bytes);
    },
    (e) => {
      const failed = { code: "INTERNAL", message: String(e), passes: false };
      port.postMessage(typeof e === "string" ? e : JSON.stringify(failed));
    },
  );
}

// Only a shared worker has this.
if ("onconnect" in globalThis) {
  globalThis.onconnect = ({ ports: [tab] }) => {
    const ends = new Set();
    tab.onmessage = ({ data: { core, lock, ...stream } }) => {
      if (stream.port) open(stream, ends);
      // It is free once the tab is gone, however that came.
      else if (lock) navigator.locks.request(lock, () => ends.forEach((end) => end()));
      else loading ??= init(core && { module_or_path: core });
    };
  };
}
