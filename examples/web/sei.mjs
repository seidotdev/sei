// A device that is paired with a Space.
//
// The SDK pairs the device and carries its requests over the verified connection. Everything else is
// AG-UI over HTTP: `HttpAgent` for conversations, and a small reader of events for the operations of Sei.
import { readFile } from "node:fs/promises";
import { HttpAgent } from "@ag-ui/client";
import { SeiClient, load, newKey, pair } from "@sei_dev/sdk";

// A web page does not need this line. Node has to be given the file.
await load(await readFile(new URL(import.meta.resolve("@sei_dev/sdk/core.wasm"))));

/** What panel.mjs can draw. */
export const a2ui = {
  a2uiRendererCapabilities: {
    "1.0": {
      supportedCatalogIds: [
        "https://a2ui.org/specification/v1_0/catalogs/basic/catalog.json",
        "https://sei.dev/a2ui/catalogs/v1/catalog.json",
      ],
    },
  },
};

const sleep = (ms) => new Promise((done) => setTimeout(done, ms));

/** An error with a code, whether it came as an HTTP status, as RUN_ERROR or as an answer that was cut off. */
class SpaceError extends Error {
  constructor(code, message, status) {
    super(message);
    this.code = code;
    this.status = status;
  }
}

const cutOff = () => new SpaceError("HOST_UNREACHABLE", "the answer was cut off");

/** The events of an answer, as they arrive. */
async function* events(answer) {
  let text = "";
  for await (const piece of answer.body.pipeThrough(new TextDecoderStream())) {
    text += piece;
    const lines = text.split("\n");
    text = lines.pop();
    for (const line of lines) {
      if (line.startsWith("data:")) yield JSON.parse(line.slice(5));
    }
  }
}

export class Device {
  /** Answers an invitation. It works once. */
  static async pair(label, invitation) {
    const device = new Device();
    // This text holds a private key. An application keeps it in a safe place, to start again with it.
    device.known = await pair(invitation, { label });
    device.connect();
    device.id = (await device.capabilities()).device;
    return device;
  }

  connect() {
    this.sei = new SeiClient(this.known, {
      changed: (known) => {
        this.known = known;
      },
    });
  }

  /** One HTTP request. Throws if it was refused. */
  async http(path, init) {
    const answer = await this.sei.fetch(path, init);
    if (answer.ok) return answer;
    const { code, message } = (await answer.json()).error;
    throw new SpaceError(code, message, answer.status);
  }

  /** The versions that this Space speaks, and the operations that this device may use. */
  async capabilities() {
    const answer = await this.http("/ag-ui/capabilities");
    return (await answer.json()).custom.sei;
  }

  /** The events of one operation of Sei. */
  async *run(sei, { signal, ...more } = {}) {
    const input = {
      threadId: "system:client",
      runId: newKey(),
      messages: [],
      forwardedProps: { sei: { version: "1.0", ...sei } },
      ...more,
    };
    const answer = await this.http("/ag-ui", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(input),
      signal,
    });
    for await (const event of events(answer)) {
      if (event.type === "RUN_ERROR") throw new SpaceError(event.code, event.message);
      yield event;
    }
  }

  /**
   * All events of a query or a command. Only RUN_FINISHED is a success. If the connection is lost, this asks
   * again: a query changes nothing, and Sei carries a command out once for each `operationId`.
   */
  async all(sei, more) {
    for (let attempt = 1; ; attempt++) {
      try {
        const seen = [];
        for await (const event of this.run(sei, more)) seen.push(event);
        if (seen.at(-1)?.type !== "RUN_FINISHED") throw cutOff();
        return seen;
      } catch (error) {
        if (error.code !== "HOST_UNREACHABLE" || attempt === 4) throw error;
        await sleep(100 * attempt);
      }
    }
  }

  /** Reads something. */
  async query(operation, args = {}) {
    const seen = await this.all({ kind: "query", operation, arguments: args });
    return seen.at(-1).result;
  }

  /** Changes something. Give the same `operationId` to send the same command again. */
  async command(operation, args = {}, operationId = newKey()) {
    const seen = await this.all({ kind: "command", operation, arguments: args, operationId });
    return seen.at(-1).result;
  }

  /** Opens a panel. `args` says which one. */
  async openPanel(args) {
    const seen = await this.all({ kind: "query", operation: "panel.open", arguments: args, a2ui });
    return seen.find((event) => event.type === "ACTIVITY_SNAPSHOT");
  }

  /** Watches until `stop()`. `seen` grows, and `ended` says why it ended by itself. */
  observe(operation, args = {}) {
    const abort = new AbortController();
    const watch = {
      seen: [],
      ended: undefined,
      stop: () => abort.abort(),
    };
    const read = async () => {
      const sei = { kind: "observe", operation, arguments: args, a2ui };
      for await (const event of this.run(sei, { signal: abort.signal })) watch.seen.push(event);
      return "it was over";
    };
    watch.over = read()
      .catch((error) => error.code ?? error.message)
      .then((why) => {
        watch.ended = why;
      });
    return watch;
  }

  /** The official client for AG-UI, in a conversation. */
  agent(threadId) {
    return new HttpAgent({ url: "http://sei/ag-ui", threadId, fetch: this.sei.fetch });
  }

  /** The official client, only watching a conversation. Its `messages` grow until `abortRun()`. */
  follow(target) {
    const agent = this.agent("system:follow");
    const sei = { version: "1.0", kind: "observe", operation: "session.follow", arguments: { target }, a2ui };
    agent.runAgent({ forwardedProps: { sei } }).catch(() => {});
    return agent;
  }
}

/**
 * One turn with the official client. Without `content`, it sends what the agent already holds: results of
 * tools, answers to questions, or the same message again after its answer was lost.
 */
export async function turn(agent, content, parameters = {}) {
  if (content) agent.addMessage({ id: newKey(), role: "user", content });
  let end;
  let failure;
  const panels = [];
  const { newMessages } = await agent.runAgent(
    { forwardedProps: { sei: { version: "1.0", a2ui } }, ...parameters },
    {
      onActivitySnapshotEvent: ({ event }) => {
        panels.push(event);
      },
      onRunErrorEvent: ({ event }) => {
        failure = event;
      },
      onRunFinishedEvent: (finished) => {
        end = finished;
      },
    },
  );
  // `runAgent()` does not throw for a RUN_ERROR, nor for an answer that was cut off.
  if (failure) throw new SpaceError(failure.code, failure.message);
  if (!end) throw cutOff();
  const said = newMessages.filter((message) => message.role === "assistant" && message.content);
  // After an interrupt the official client passes on no result, but the event has it.
  const { result } = end.event;
  return {
    outcome: end.outcome,
    interrupts: end.interrupts ?? [],
    calls: end.pendingToolCallIds ?? result.pendingToolCallIds,
    result,
    panels,
    newMessages,
    said,
    text: said.map((message) => message.content).join(""),
  };
}

/**
 * Starts a turn and loses the connection at the first words. Gives those words, and whether the turn had ended
 * by then. The agent holds afterwards what it had sent, so that `turn(agent)` sends the same again.
 */
export async function lostTurn(agent, parameters) {
  const sent = structuredClone(agent.messages);
  let words = "";
  let finished = false;
  const losing = agent.runAgent(parameters, {
    onTextMessageContentEvent: ({ event }) => {
      words += event.delta;
      agent.abortRun();
    },
    onRunFinishedEvent: () => {
      finished = true;
    },
  });
  await losing.catch(() => {});
  agent.setMessages(sent);
  return { words, finished };
}
