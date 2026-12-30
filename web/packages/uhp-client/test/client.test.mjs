import assert from "node:assert/strict";
import test from "node:test";

test("package exports are built", async () => {
  const module = await import("../dist/index.js");
  assert.equal(typeof module.BridgeClient, "function");
  assert.equal(typeof module.LiveSession, "function");
});

test("closing a stream rejects pending and future actions immediately", async () => {
  class FakeWebSocket extends EventTarget {
    static CONNECTING = 0;
    static OPEN = 1;
    static CLOSING = 2;
    static CLOSED = 3;
    static instances = [];

    readyState = FakeWebSocket.CONNECTING;
    sent = [];

    constructor(url, protocols) {
      super();
      this.protocols = protocols;
      FakeWebSocket.instances.push(this);
      queueMicrotask(() => {
        this.readyState = FakeWebSocket.OPEN;
        this.dispatchEvent(new Event("open"));
        // The bridge authenticates from the upgrade's subprotocols.
        if (protocols?.includes("luvus.ticket.ticket")) {
          this.server({
            type: "ready",
            expires_at: Math.floor(Date.now() / 1_000) + 60,
            authority: { mode: "control", scopes: [] },
          });
        }
      });
    }

    send(raw) {
      const frame = JSON.parse(raw);
      this.sent.push(frame);
      if (frame.type === "stream.open") {
        this.server({ type: "response", id: frame.id, result: { type: "terminal_backend_stream" } });
      }
    }

    close() {
      this.readyState = FakeWebSocket.CLOSED;
    }

    server(frame) {
      const event = new Event("message");
      Object.defineProperty(event, "data", { value: JSON.stringify(frame) });
      this.dispatchEvent(event);
    }
  }

  const previous = globalThis.WebSocket;
  globalThis.WebSocket = FakeWebSocket;
  try {
    const { BridgeClient } = await import("../dist/index.js");
    const bridge = new BridgeClient("ws://bridge.test", () => ({ ticket: "ticket" }), () => {});
    await bridge.connect();
    assert.deepEqual(FakeWebSocket.instances[0].protocols, ["luvus.web", "luvus.ticket.ticket"]);
    assert.equal(FakeWebSocket.instances[0].sent.length, 0, "credentials never travel as a frame");
    const stream = await bridge.openStream("terminal.backend.control", {}, () => {}, () => {});
    const pending = stream.action("send_key", { key: "enter" });
    FakeWebSocket.instances[0].server({
      type: "stream.closed",
      stream_id: stream.id,
      reason: "upstream closed",
    });

    await assert.rejects(pending, (error) => error.code === "stale_stream");
    await assert.rejects(
      stream.action("send_key", { key: "enter" }),
      (error) => error.code === "stale_stream",
    );

    const closingStream = await bridge.openStream("terminal.backend.control", {}, () => {}, () => {});
    const closingAction = closingStream.action("send_key", { key: "enter" });
    FakeWebSocket.instances[0].readyState = FakeWebSocket.CLOSING;
    assert.doesNotThrow(() => closingStream.close());
    await assert.rejects(closingAction, (error) => error.code === "stale_stream");
    bridge.close();
  } finally {
    globalThis.WebSocket = previous;
  }
});

test("credentials become WebSocket subprotocols only when they are tokens", async () => {
  const { bridgeProtocols } = await import("../dist/index.js");
  assert.deepEqual(bridgeProtocols({}), ["luvus.web"]);
  assert.deepEqual(bridgeProtocols({ ticket: "T-1_x", code: "C0de" }), ["luvus.web", "luvus.ticket.T-1_x", "luvus.code.C0de"]);
  assert.equal(bridgeProtocols({ ticket: "has space" }), undefined);
  assert.equal(bridgeProtocols({ code: "a,b" }), undefined);
  assert.equal(bridgeProtocols({ code: "" }), undefined);
  assert.equal(bridgeProtocols({ ticket: "a".repeat(129) }), undefined);
});

test("direction controls never reach the page from a frame", async () => {
  const { parseFrame } = await import("../dist/index.js");
  const frame = parseFrame(JSON.stringify({
    type: "response",
    id: "1",
    result: { panes: [{ title: "build\u202Egnp.exe", tags: ["a\u2066b\u2069"] }], "k\u202Dey": 1 },
  }));
  assert.deepEqual(frame.result, { panes: [{ title: "buildgnp.exe", tags: ["ab"] }], key: 1 });
  const escaped = parseFrame('{"type":"error","code":"x","message":"one\\u202etwo"}');
  assert.equal(escaped.message, "onetwo");
  const plain = parseFrame('{"type":"pong"}');
  assert.deepEqual(plain, { type: "pong" });
});

test("terminal text keeps direction controls for its cursor offset", async () => {
  const { parseFrame } = await import("../dist/index.js");
  const frame = parseFrame(JSON.stringify({
    type: "stream.frame",
    stream_id: "control",
    frame: {
      event: "terminal.frame",
      data: { text: "a\u202Eb", cursor: { offset: 3, padding_cells: 0 }, pane_id: "p\u202E1" },
    },
  }));
  assert.equal(frame.frame.data.text, "a\u202Eb");
  assert.equal(frame.frame.data.cursor.offset, 3);
  assert.equal(frame.frame.data.pane_id, "p1");
});
