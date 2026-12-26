/** Load the core. Only needed where it does not lie next to this file, and before anything else. */
export function load(source?: BufferSource | Response | URL | string): Promise<unknown>;

export class SeiError extends Error {
  /** One of the protocol's error codes, such as `SCOPE_FORBIDDEN`. */
  code: string;
  /** With `HOST_UNREACHABLE`, `reason` says why, if that is known. The SDK Quickstart lists them. */
  details?: any;
  /** Whether trying again can help without anybody doing something first. */
  passes: boolean;
}

/** A key for one change. The same change asked for again with it is made once. */
export function newKey(): string;

/**
 * Answer an invitation. Gives the text to keep for {@link SeiClient}: it holds a private key, so
 * keep it where only this page can read it.
 */
export function pair(invitation: string, options?: { label?: string }): Promise<string>;

/**
 * The text to keep instead of `space`, when the Space uses another relay now or moved while this page
 * was away. `link` is what `sei space link` prints, and is good for five minutes. This is no pairing:
 * the device stays the same.
 */
export function moved(space: string, link: string): Promise<string>;

export type Seen = { cursor?: string } & (
  | {
      /** In the history for good. If its text was shown live in `block`, it takes its place. */
      type: "event";
      event: { id: string; kind: string; seq: number; payload_json: any; [more: string]: unknown };
      block?: string;
    }
  /** Live text, at the end of what `block` shows or in place of it. */
  | { type: "text"; block: string; text: string; replace: boolean }
  /** Part of the history was purged here. */
  | { type: "purged" }
  /** What follows happens now. */
  | { type: "caught_up" }
  /** Forget everything shown so far: the history comes anew. */
  | { type: "reset" }
  /** The Session does nothing more for now. */
  | { type: "settled"; status: string }
);

/** A Space this browser is paired with. */
export class SeiClient {
  /** `changed` gets the text to keep from then on, when the Space can be found elsewhere. */
  constructor(known: string, options?: { changed?: (known: string) => void });
  /**
   * Ask for something, as in the protocol. Give a change a `key`: only then is it safe to ask
   * again when the connection is lost, which this does.
   */
  call(method: string, params?: object, options?: { key?: string }): Promise<any>;
  /**
   * The `fetch` to give to an AG-UI client: it sends one request, such as `POST /ag-ui`, to this
   * Space over a verified connection, whatever host the address names. It never sends a request
   * twice. Requests made at the same time never wait for each other.
   */
  fetch: typeof fetch;
  /**
   * See what a Session did and does, until it has nothing more to do, also while the connection
   * comes and goes. `cursor` is where an earlier follower had come to.
   */
  follow(session: string, options?: { cursor?: string }): AsyncGenerator<Seen, void, void>;
  /** Close the connection for requests. The next request opens one again. */
  close(): Promise<void>;
}
