import type { JsonObject } from "./types.js";

type ReadyFrame = {
  type: "ready";
  ticket?: string;
  expires_at?: number;
  expires_on_close?: true;
  authority: { mode: "read_only" | "control"; scopes: string[] };
};

type ServerFrame =
  | ReadyFrame
  | { type: "response"; id: string; result?: unknown; error?: JsonObject }
  | { type: "stream.frame"; stream_id: string; frame: JsonObject }
  | { type: "stream.closed"; stream_id: string; reason: string }
  | { type: "devices"; devices: JsonObject }
  | { type: "error"; code: string; message: string }
  | { type: "pong" };

export class BridgeError extends Error {
  constructor(
    message: string,
    readonly code = "bridge_error",
  ) {
    super(message);
  }
}

export interface StreamHandle {
  readonly id: string;
  action(action: string, params: JsonObject): Promise<unknown>;
  close(): void;
}

type Pending = {
  resolve: (value: unknown) => void;
  reject: (reason: unknown) => void;
  timer: ReturnType<typeof setTimeout>;
  streamId?: string;
};

type StreamState = {
  onFrame: (frame: JsonObject) => void;
  onClose: (reason: string) => void;
};

const ID_PATTERN = /^[A-Za-z0-9._:-]{1,128}$/;
const BRIDGE_PROTOCOL = "luvus.web";
const TOKEN_PATTERN = /^[A-Za-z0-9_-]{1,128}$/;

/**
 * The WebSocket subprotocols for one connection. A page's WebSocket cannot
 * send headers, so the ticket and pairing code travel in the upgrade request
 * as two more subprotocols, and the bridge checks them as the socket opens.
 * `undefined` when a credential is not a token the bridge could ever accept.
 */
export function bridgeProtocols(credential: { ticket?: string; code?: string }): string[] | undefined {
  const protocols = [BRIDGE_PROTOCOL];
  for (const [prefix, value] of [["luvus.ticket.", credential.ticket], ["luvus.code.", credential.code]] as const) {
    if (value === undefined) continue;
    if (!TOKEN_PATTERN.test(value)) return undefined;
    protocols.push(prefix + value);
  }
  return protocols;
}

export class BridgeClient extends EventTarget {
  #socket: WebSocket | undefined;
  #pending = new Map<string, Pending>();
  #streams = new Map<string, StreamState>();
  #counter = 0;
  #ready: ReadyFrame | undefined;
  #connectPromise: Promise<ReadyFrame> | undefined;

  constructor(
    readonly url: string,
    private readonly credential: () => { ticket?: string; code?: string },
    private readonly storeTicket: (ticket: string) => void,
  ) {
    super();
  }

  get ready(): ReadyFrame | undefined {
    return this.#ready;
  }

  connect(signal?: AbortSignal): Promise<ReadyFrame> {
    if (this.#ready && this.#socket?.readyState === WebSocket.OPEN) {
      return Promise.resolve(this.#ready);
    }
    if (this.#connectPromise) return this.#connectPromise;
    this.#connectPromise = this.#connect(signal).finally(() => {
      this.#connectPromise = undefined;
    });
    return this.#connectPromise;
  }

  async #connect(signal?: AbortSignal): Promise<ReadyFrame> {
    this.close("replaced");
    const protocols = bridgeProtocols(this.credential());
    if (!protocols) throw new BridgeError("Pairing or ticket was rejected", "forbidden");
    const socket = new WebSocket(this.url, protocols);
    this.#socket = socket;
    const ready = await new Promise<ReadyFrame>((resolve, reject) => {
      const timer = setTimeout(() => fail(new BridgeError("Bridge connection timed out", "timeout")), 8_000);
      const onAbort = () => fail(new DOMException("Connection aborted", "AbortError"));
      const cleanup = () => {
        clearTimeout(timer);
        signal?.removeEventListener("abort", onAbort);
      };
      const fail = (error: unknown) => {
        cleanup();
        socket.close();
        reject(error);
      };
      signal?.addEventListener("abort", onAbort, { once: true });
      socket.addEventListener("error", () => fail(new BridgeError("Could not reach the bridge", "unavailable")), { once: true });
      socket.addEventListener("close", (event) => fail(new BridgeError(event.reason || "Bridge closed", "closed")), { once: true });
      socket.addEventListener("message", (event) => {
        const frame = parseFrame(event.data);
        if (frame.type === "ready") {
          cleanup();
          resolve(frame);
        } else if (frame.type === "error") {
          fail(new BridgeError(frame.message, frame.code));
        } else {
          fail(new BridgeError("Unexpected bridge handshake", "invalid_frame"));
        }
      }, { once: true });
    });
    if (ready.ticket) this.storeTicket(ready.ticket);
    this.#ready = ready;
    socket.addEventListener("message", (event) => this.#onMessage(event.data));
    socket.addEventListener("close", (event) => this.#onClose(event.reason || "connection closed"));
    return ready;
  }

  request(method: string, params: JsonObject = {}, timeoutMs = 10_000): Promise<unknown> {
    const id = this.#nextId("req");
    return this.#sendPending(id, { type: "request", id, method, params }, timeoutMs);
  }

  async openStream(
    method: string,
    params: JsonObject,
    onFrame: (frame: JsonObject) => void,
    onClose: (reason: string) => void,
  ): Promise<StreamHandle> {
    const id = this.#nextId("stream");
    this.#streams.set(id, { onFrame, onClose });
    try {
      await this.#sendPending(id, { type: "stream.open", id, method, params }, 10_000);
    } catch (error) {
      this.#streams.delete(id);
      throw error;
    }
    return {
      id,
      action: (action, actionParams) => {
        if (!this.#streams.has(id)) {
          return Promise.reject(new BridgeError("Terminal stream is closed", "stale_stream"));
        }
        const actionId = this.#nextId("action");
        return this.#sendPending(actionId, {
          type: "stream.action",
          stream_id: id,
          id: actionId,
          action,
          params: actionParams,
        }, 10_000, id);
      },
      close: () => {
        this.#streams.delete(id);
        this.#rejectStream(id, new BridgeError("Terminal stream is closed", "stale_stream"));
        try {
          this.#send({ type: "stream.close", stream_id: id });
        } catch {
          // Local cleanup is complete even when the socket is already closing.
        }
      },
    };
  }

  close(reason = "client closed"): void {
    const socket = this.#socket;
    this.#socket = undefined;
    this.#ready = undefined;
    if (socket && socket.readyState < WebSocket.CLOSING) socket.close(1000, reason.slice(0, 120));
    this.#rejectAll(new BridgeError(reason, "closed"));
  }

  #sendPending(id: string, frame: JsonObject, timeoutMs: number, streamId?: string): Promise<unknown> {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        this.#pending.delete(id);
        reject(new BridgeError("Bridge request timed out", "timeout"));
      }, timeoutMs);
      this.#pending.set(id, { resolve, reject, timer, ...(streamId ? { streamId } : {}) });
      try {
        this.#send(frame);
      } catch (error) {
        clearTimeout(timer);
        this.#pending.delete(id);
        reject(error);
      }
    });
  }

  #send(frame: JsonObject): void {
    if (!this.#socket || this.#socket.readyState !== WebSocket.OPEN || !this.#ready) {
      throw new BridgeError("Bridge is not connected", "disconnected");
    }
    this.#socket.send(JSON.stringify(frame));
  }

  #onMessage(raw: unknown): void {
    let frame: ServerFrame;
    try {
      frame = parseFrame(raw);
    } catch {
      this.close("invalid bridge frame");
      return;
    }
    if (frame.type === "response") {
      const pending = this.#pending.get(frame.id);
      if (!pending) return;
      clearTimeout(pending.timer);
      this.#pending.delete(frame.id);
      if (frame.error) {
        pending.reject(new BridgeError(String(frame.error.message ?? "Request failed"), String(frame.error.code ?? "request_failed")));
      } else {
        pending.resolve(frame.result);
      }
      return;
    }
    if (frame.type === "stream.frame") {
      this.#streams.get(frame.stream_id)?.onFrame(frame.frame);
      return;
    }
    if (frame.type === "stream.closed") {
      const stream = this.#streams.get(frame.stream_id);
      this.#streams.delete(frame.stream_id);
      this.#rejectStream(frame.stream_id, new BridgeError(frame.reason || "Terminal stream is closed", "stale_stream"));
      stream?.onClose(frame.reason);
      return;
    }
    if (frame.type === "devices") {
      this.dispatchEvent(new CustomEvent("devices", { detail: frame.devices }));
      return;
    }
    if (frame.type === "error") {
      this.dispatchEvent(new CustomEvent("protocol-error", { detail: frame }));
    }
  }

  #onClose(reason: string): void {
    if (!this.#socket) return;
    this.#socket = undefined;
    this.#ready = undefined;
    this.#rejectAll(new BridgeError(reason, "closed"));
    this.dispatchEvent(new CustomEvent("disconnected", { detail: reason }));
  }

  #rejectAll(error: Error): void {
    for (const pending of this.#pending.values()) {
      clearTimeout(pending.timer);
      pending.reject(error);
    }
    this.#pending.clear();
    for (const stream of this.#streams.values()) stream.onClose(error.message);
    this.#streams.clear();
  }

  #rejectStream(streamId: string, error: Error): void {
    for (const [id, pending] of this.#pending) {
      if (pending.streamId !== streamId) continue;
      clearTimeout(pending.timer);
      pending.reject(error);
      this.#pending.delete(id);
    }
  }

  #nextId(prefix: string): string {
    const id = `${prefix}-${Date.now().toString(36)}-${(++this.#counter).toString(36)}`;
    if (!ID_PATTERN.test(id)) throw new BridgeError("Could not create request id");
    return id;
  }
}

// Unicode direction overrides, embeddings and isolates. Pane titles, Git
// branches, agent names and terminal text all reach the page as frames, and one
// of these characters would let a label display as different text, such as one
// pane's title passing for another's. Terminals do not reorder text for them
// either, so they are removed here for every frame, and from terminal text as
// the terminal view draws it.
const DIRECTION_CONTROL = /[\u202A-\u202E\u2066-\u2069]/;
const DIRECTION_CONTROLS = /[\u202A-\u202E\u2066-\u2069]/g;
// The same characters written as JSON escapes.
const ESCAPED_DIRECTION_CONTROL = /\\u20(?:2[a-eA-E]|6[6-9])/;

/** `text` without Unicode direction controls. */
export function stripDirectionControls(text: string): string {
  return text.replace(DIRECTION_CONTROLS, "");
}

export function withoutDirectionControls<T>(value: T): T {
  if (typeof value === "string") return value.replace(DIRECTION_CONTROLS, "") as T;
  if (Array.isArray(value)) return value.map((item) => withoutDirectionControls(item)) as T;
  if (value && typeof value === "object") {
    const clean: Record<string, unknown> = {};
    for (const [key, item] of Object.entries(value)) {
      // Defined, not assigned, so a "__proto__" key stays a plain key.
      Object.defineProperty(clean, withoutDirectionControls(key), {
        value: withoutDirectionControls(item),
        enumerable: true,
        writable: true,
        configurable: true,
      });
    }
    return clean as T;
  }
  return value;
}

/**
 * Every string loses its direction controls except terminal text. A terminal
 * frame's cursor offset counts them, so the terminal view drops them as it
 * draws and the caret stays where the server put it.
 */
function withoutFrameDirectionControls(parsed: unknown): unknown {
  const frame = parsed as { type?: unknown; frame?: { event?: unknown; data?: { text?: unknown } } } | null;
  const data = frame?.type === "stream.frame" && frame.frame?.event === "terminal.frame" ? frame.frame.data : undefined;
  const clean = withoutDirectionControls(parsed);
  if (data && typeof data.text === "string") {
    (clean as { frame: { data: { text: string } } }).frame.data.text = data.text;
  }
  return clean;
}

export function parseFrame(raw: unknown): ServerFrame {
  if (typeof raw !== "string") throw new BridgeError("Binary bridge frame rejected", "invalid_frame");
  let parsed: unknown = JSON.parse(raw);
  // Most frames contain none, and skip the walk.
  if (DIRECTION_CONTROL.test(raw) || ESCAPED_DIRECTION_CONTROL.test(raw)) parsed = withoutFrameDirectionControls(parsed);
  if (!parsed || typeof parsed !== "object" || typeof (parsed as { type?: unknown }).type !== "string") {
    throw new BridgeError("Invalid bridge frame", "invalid_frame");
  }
  return parsed as ServerFrame;
}
