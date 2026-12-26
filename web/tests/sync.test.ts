import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  rpc,
  useSync,
  type Detail,
  type Snapshot,
  type Sync,
  type Turn,
} from "../src/sync";

const ORIGIN = "http://xh.test:8080";

class MockWebSocket {
  static instances: MockWebSocket[] = [];
  readonly url: string;
  readyState = 0;
  sent: string[] = [];
  closeCalls: { code?: number; reason?: string }[] = [];
  onopen: ((event: Event) => void) | null = null;
  onmessage: ((event: MessageEvent) => void) | null = null;
  onerror: ((event: Event) => void) | null = null;
  onclose: ((event: CloseEvent) => void) | null = null;

  constructor(url: string) {
    this.url = url;
    MockWebSocket.instances.push(this);
  }

  open(): void {
    this.readyState = 1;
    this.onopen?.(new Event("open"));
  }

  send(data: string): void {
    this.sent.push(data);
  }

  frame(frame: unknown): void {
    this.onmessage?.({ data: JSON.stringify(frame) } as MessageEvent);
  }

  text(data: string): void {
    this.onmessage?.({ data } as MessageEvent);
  }

  serverClose(code: number, reason = ""): void {
    this.readyState = 3;
    this.onclose?.({ code, reason, wasClean: false } as CloseEvent);
  }

  close(code?: number, reason?: string): void {
    this.closeCalls.push({ code, reason });
    this.readyState = 3;
    this.onclose?.({
      code: code ?? 1000,
      reason: reason ?? "",
      wasClean: true,
    } as CloseEvent);
  }
}

interface FakeResponse {
  ok: boolean;
  status: number;
  text(): Promise<string>;
}

function jsonResponse(status: number, body: unknown): FakeResponse {
  const text = typeof body === "string" ? body : JSON.stringify(body);
  return {
    ok: status >= 200 && status < 300,
    status,
    text: async () => text,
  };
}

function wsUrl(path: string, params: Record<string, string> = {}): string {
  const url = new URL(path, ORIGIN);
  url.protocol = "ws:";
  for (const [key, value] of Object.entries(params))
    url.searchParams.set(key, value);
  return url.toString();
}

function summary(id: string, title = id) {
  return { id, title, seq: 1, running: null, queued: 0, connected: 0 };
}

function turn(id: string, overrides: Partial<Turn> = {}): Turn {
  return {
    id,
    prompt: `prompt ${id}`,
    output: "",
    status: "completed",
    ...overrides,
  };
}

function snapshot(id: string, seq: number, turns: Turn[] = []): Snapshot {
  return { id, title: `Session ${id}`, seq, turns };
}

function detail(turnId: string, text = "checking"): Detail {
  return {
    turn: turnId,
    at: { offset: 0, seq: 1 },
    kind: "Thinking",
    text,
  };
}

function ready(
  session: string,
  seq: number,
  connected = 1,
  extra: Record<string, unknown> = {},
) {
  return {
    type: "ready",
    protocol: 1,
    provider: "openai",
    providers: ["openai"],
    steering: true,
    views: true,
    models: [{ id: "m", efforts: ["low"], context_window: 100000 }],
    effort: "low",
    directory: "/repo",
    workspace: { root: "/repo", mode: "edit", device: 1, inode: 2 },
    compaction: {
      phase: "idle",
      percent: 0,
      automatic: false,
    },
    model: "m",
    session,
    seq,
    connected,
    ...extra,
  };
}

function sessionIdFrom(socket: MockWebSocket): string | null {
  return new URL(socket.url).searchParams.get("session");
}

function viewSocket(): MockWebSocket {
  const sockets = MockWebSocket.instances.filter(
    (socket) => sessionIdFrom(socket) !== null,
  );
  const socket = sockets[sockets.length - 1];
  if (!socket) throw new Error("no view socket");
  return socket;
}

function browseSocket(): MockWebSocket {
  const sockets = MockWebSocket.instances.filter(
    (item) => sessionIdFrom(item) === null,
  );
  const socket = sockets[sockets.length - 1];
  if (!socket) throw new Error("no browse socket");
  return socket;
}

let cleanup: Sync[] = [];
let fetchMock: ReturnType<typeof vi.fn>;
let windowStub: EventTarget;

function createSync(): Sync {
  const sync = useSync();
  cleanup.push(sync);
  return sync;
}

beforeEach(() => {
  vi.useFakeTimers();
  MockWebSocket.instances = [];
  windowStub = new EventTarget();
  vi.stubGlobal("window", windowStub);
  vi.stubGlobal("location", { origin: ORIGIN });
  vi.stubGlobal("WebSocket", MockWebSocket);
  fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const url = String(input);
    if (url.endsWith("/api/v1/me")) return jsonResponse(200, { user: "x" });
    return jsonResponse(404, { message: "not found" });
  });
  vi.stubGlobal("fetch", fetchMock);
});

afterEach(() => {
  for (const sync of cleanup) sync.stop();
  cleanup = [];
  vi.clearAllTimers();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("browse stream", () => {
  it("opens the origin websocket without query and replaces sessions", () => {
    const sync = createSync();
    sync.start();
    expect(MockWebSocket.instances).toHaveLength(1);
    const socket = browseSocket();
    expect(socket.url).toBe(wsUrl("/api/v1/ws"));
    expect(sync.listed).toBe(false);
    expect(sync.online).toBe(false);

    socket.open();
    expect(sync.online).toBe(true);
    socket.frame({ type: "sessions", sessions: [summary("a")] });
    expect(sync.listed).toBe(true);
    expect(sync.sessions.map((item) => item.id)).toEqual(["a"]);

    socket.frame({
      type: "sessions",
      sessions: [summary("a", "renamed"), summary("b")],
    });
    expect(sync.sessions.map((item) => item.title)).toEqual(["renamed", "b"]);
    expect(sync.sessions).toHaveLength(2);
  });

  it("uses wss for an https origin", () => {
    vi.stubGlobal("location", { origin: "https://xh.example:8443" });
    const sync = createSync();
    sync.start();
    const url = new URL(browseSocket().url);
    expect(url.protocol).toBe("wss:");
    expect(url.host).toBe("xh.example:8443");
    expect(url.pathname).toBe("/api/v1/ws");
  });

  it("reconnects browse with exponential backoff", () => {
    const sync = createSync();
    sync.start();
    const first = browseSocket();
    first.open();
    first.serverClose(1006);
    expect(sync.online).toBe(false);

    vi.advanceTimersByTime(499);
    expect(MockWebSocket.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(2);
    const second = browseSocket();
    expect(second.url).toBe(wsUrl("/api/v1/ws"));

    second.serverClose(1006);
    vi.advanceTimersByTime(999);
    expect(MockWebSocket.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(3);

    const third = browseSocket();
    third.open();
    third.serverClose(1006);
    vi.advanceTimersByTime(500);
    expect(MockWebSocket.instances).toHaveLength(4);
  });
});

describe("watch stream", () => {
  it("keeps browse alive and applies snapshot, agents, details, ready and presence", () => {
    const sync = createSync();
    sync.start();
    const browse = browseSocket();
    browse.open();

    sync.watch("s1");
    expect(MockWebSocket.instances).toHaveLength(2);
    const view = viewSocket();
    expect(view.url).toBe(wsUrl("/api/v1/ws", { session: "s1" }));
    expect(browse.closeCalls).toHaveLength(0);

    view.open();
    const snap = snapshot("s1", 7, [turn("t1")]);
    view.frame({ type: "snapshot", session: snap });
    expect(sync.snapshot).toEqual(snap);
    expect(sync.current).toBe("s1");

    view.frame({
      type: "agents",
      parent_waiting: true,
      agents: [
        {
          name: "worker",
          profile: "default",
          report: "final",
          approval: {
            id: "ap1",
            tool: "shell",
            summary: "Run",
            user_only: false,
          },
          running: true,
          queued: 1,
          state: "working",
          task: "inspect",
        },
      ],
    });
    expect(sync.agents).toHaveLength(1);
    expect(sync.agents[0].name).toBe("worker");
    expect(sync.agents[0].approval?.id).toBe("ap1");
    expect(sync.agents[0].running).toBe(true);
    expect(sync.parentWaiting).toBe(true);

    view.frame({
      type: "details",
      session: "s1",
      reset: true,
      rows: [detail("t1", "first")],
    });
    expect(sync.details.map((row) => row.text)).toEqual(["first"]);

    view.frame({
      type: "details",
      session: "s1",
      reset: false,
      rows: [detail("t1", "second")],
    });
    expect(sync.details.map((row) => row.text)).toEqual(["first", "second"]);

    view.frame({ type: "details", session: "other", reset: true, rows: [] });
    expect(sync.details.map((row) => row.text)).toEqual(["first", "second"]);

    view.frame(ready("s1", 7, 2));
    expect(sync.ready?.session).toBe("s1");
    expect(sync.connected).toBe(2);
    expect(sync.workspace?.root).toBe("/repo");
    expect(sync.compaction?.phase).toBe("idle");

    view.frame({ type: "presence", session: "s1", connected: 3 });
    expect(sync.connected).toBe(3);

    view.frame({
      type: "compaction",
      session: "s1",
      state: {
        phase: "summarizing",
        percent: 40,
        automatic: true,
        started_at_ms: 9,
      },
    });
    expect(sync.compaction?.phase).toBe("summarizing");
    expect(sync.ready?.compaction?.phase).toBe("summarizing");
  });

  it("applies live events incrementally like Snapshot::apply", () => {
    const sync = createSync();
    sync.watch("s1");
    const view = viewSocket();
    view.open();
    view.frame({ type: "snapshot", session: snapshot("s1", 1, []) });
    view.frame(ready("s1", 1));

    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 2, kind: "queued", id: "A", prompt: "hello" },
    });
    expect(sync.snapshot?.turns).toMatchObject([
      { id: "A", status: "queued", output: "" },
    ]);
    expect(sync.snapshot?.seq).toBe(2);

    vi.setSystemTime(5_000);
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 3, kind: "started", id: "A" },
    });
    expect(sync.mainStartedAtMs).toBe(5_000);
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 4, kind: "delta", id: "A", text: "hel" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 5, kind: "delta", id: "A", text: "lo" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 6, kind: "usage", id: "A", context_tokens: 42 },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 7, kind: "queued", id: "B", prompt: "next" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: {
        seq: 8,
        kind: "guided",
        id: "A",
        input: { id: "B", prompt: "next", at: { offset: 5, seq: 5 } },
      },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 9, kind: "queued", id: "C", prompt: "cancel me" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 10, kind: "withdrawn", id: "C" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: {
        seq: 11,
        kind: "tool",
        id: "A",
        step: {
          index: 0,
          name: "read",
          status: "running",
          at: { offset: 5, seq: 5 },
        },
      },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: {
        seq: 12,
        kind: "tool",
        id: "A",
        step: {
          index: 0,
          name: "read",
          status: "done",
          at: { offset: 5, seq: 5 },
        },
      },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 13, kind: "finished", id: "A", status: "completed" },
    });
    expect(sync.mainStartedAtMs).toBeNull();
    view.frame({
      type: "event",
      session: "s1",
      event: {
        seq: 14,
        kind: "selected",
        choice: { model: "m2", effort: "high" },
      },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: {
        seq: 15,
        kind: "tools_changed",
        workspace: { root: "/repo", mode: "full", device: 1, inode: 2 },
      },
    });

    const turns = sync.snapshot?.turns ?? [];
    expect(turns).toHaveLength(1);
    expect(turns[0].id).toBe("A");
    expect(turns[0].output).toBe("hello");
    expect(turns[0].status).toBe("completed");
    expect(turns[0].context_tokens).toBe(42);
    expect(turns[0].guidance).toEqual([
      { id: "B", prompt: "next", at: { offset: 5, seq: 5 } },
    ]);
    expect(turns[0].tools).toMatchObject([
      { index: 0, name: "read", status: "done" },
    ]);
    expect(sync.snapshot?.choice).toEqual({ model: "m2", effort: "high" });
    expect(sync.workspace?.mode).toBe("full");
    expect(sync.ready?.workspace?.mode).toBe("full");
    expect(sync.snapshot?.seq).toBe(15);
  });

  it("tracks main turn start time from ready and event ends", () => {
    const sync = createSync();
    sync.watch("s1");
    const view = viewSocket();
    view.open();
    view.frame({
      type: "snapshot",
      session: snapshot("s1", 1, [
        turn("A", { status: "running", stats: undefined }),
      ]),
    });
    view.frame(ready("s1", 1, 3, { running_started_at_ms: 12_345 }));
    expect(sync.mainStartedAtMs).toBe(12_345);

    view.frame({
      type: "snapshot",
      session: snapshot("s1", 1, []),
    });
    view.frame(ready("s1", 1, 3));
    expect(sync.mainStartedAtMs).toBeNull();

    vi.setSystemTime(20_000);
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 2, kind: "queued", id: "B", prompt: "first" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 3, kind: "started", id: "B" },
    });
    expect(sync.mainStartedAtMs).toBe(20_000);

    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 4, kind: "queued", id: "C", prompt: "cancel me" },
    });
    view.frame({
      type: "event",
      session: "s1",
      event: { seq: 5, kind: "finished", id: "C", status: "cancelled" },
    });
    expect(sync.mainStartedAtMs).toBe(20_000);

    view.frame({
      type: "event",
      session: "s1",
      event: {
        seq: 6,
        kind: "finished",
        id: "B",
        status: "completed",
        stats: { elapsed_ms: 4_200 },
      },
    });
    expect(sync.mainStartedAtMs).toBeNull();
    expect(sync.snapshot?.turns[0]?.stats?.elapsed_ms).toBe(4_200);
  });

  it("ignores duplicate events and resyncs without a cursor on gaps or invalid events", () => {
    const sync = createSync();
    sync.watch("s1");
    const first = viewSocket();
    first.open();
    first.frame({ type: "snapshot", session: snapshot("s1", 5, []) });
    first.frame(ready("s1", 5));

    // Duplicate seq is ignored without reconnecting.
    first.frame({
      type: "event",
      session: "s1",
      event: { seq: 5, kind: "queued", id: "old", prompt: "old" },
    });
    expect(MockWebSocket.instances).toHaveLength(1);
    expect(sync.snapshot?.turns).toHaveLength(0);

    // A gap closes the socket and opens a fresh snapshot stream (no `after`).
    first.frame({
      type: "event",
      session: "s1",
      event: { seq: 7, kind: "queued", id: "gap", prompt: "gap" },
    });
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(first.closeCalls.length).toBeGreaterThan(0);
    const second = viewSocket();
    expect(new URL(second.url).searchParams.get("after")).toBeNull();
    expect(new URL(second.url).searchParams.get("session")).toBe("s1");
    expect(sync.snapshot?.seq).toBe(5);

    second.open();
    second.frame({ type: "snapshot", session: snapshot("s1", 7, [turn("x")]) });
    expect(sync.snapshot?.seq).toBe(7);

    // Invalid transition on an otherwise contiguous event also resyncs.
    second.frame({
      type: "event",
      session: "s1",
      event: { seq: 8, kind: "started", id: "missing" },
    });
    expect(MockWebSocket.instances).toHaveLength(3);
    expect(new URL(viewSocket().url).searchParams.get("after")).toBeNull();
  });

  it("resumes with after=seq and backoff after a disconnect", () => {
    const sync = createSync();
    sync.watch("s1");
    const first = viewSocket();
    first.open();
    first.frame({ type: "snapshot", session: snapshot("s1", 12, [turn("t")]) });
    first.frame(ready("s1", 12, 1));

    first.serverClose(1006);
    expect(sync.online).toBe(false);
    expect(sync.snapshot?.seq).toBe(12);

    vi.advanceTimersByTime(499);
    expect(MockWebSocket.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(2);
    const second = viewSocket();
    expect(new URL(second.url).searchParams.get("after")).toBe("12");
    expect(new URL(second.url).searchParams.get("session")).toBe("s1");

    second.serverClose(1006);
    vi.advanceTimersByTime(999);
    expect(MockWebSocket.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(MockWebSocket.instances).toHaveLength(3);

    const third = viewSocket();
    third.open();
    third.frame({
      type: "event",
      session: "s1",
      event: { seq: 13, kind: "queued", id: "n", prompt: "new" },
    });
    expect(sync.snapshot?.turns.map((item) => item.id)).toEqual(["t", "n"]);
  });
});

describe("heartbeat and lifecycle", () => {
  it("sends text ping every 20s, accepts pong, and reconnects after a missed pong", () => {
    const sync = createSync();
    sync.watch("s1");
    const first = viewSocket();
    first.open();

    vi.advanceTimersByTime(20_000);
    expect(first.sent).toEqual(["ping"]);
    first.text("pong");

    vi.advanceTimersByTime(20_000);
    expect(first.sent).toEqual(["ping", "ping"]);

    // Third tick sees no pong for the second ping and drops the connection.
    vi.advanceTimersByTime(20_000);
    expect(first.closeCalls.some((call) => call.code === 4000)).toBe(true);
    expect(MockWebSocket.instances).toHaveLength(1);

    vi.advanceTimersByTime(500);
    expect(MockWebSocket.instances).toHaveLength(2);
    const second = viewSocket();
    expect(new URL(second.url).searchParams.get("session")).toBe("s1");
  });

  it("watch('') leaves the session while keeping browse alive", () => {
    const sync = createSync();
    sync.start();
    const browse = browseSocket();
    browse.open();
    sync.watch("s1");
    const view = viewSocket();
    view.open();
    view.frame({ type: "snapshot", session: snapshot("s1", 3, [turn("a")]) });
    view.frame(ready("s1", 3, 2));
    view.frame({
      type: "details",
      session: "s1",
      reset: true,
      rows: [detail("a")],
    });
    view.frame({
      type: "agents",
      agents: [
        { name: "w", profile: "p", report: "final", running: false, queued: 0 },
      ],
    });

    sync.watch("");
    expect(view.closeCalls).toHaveLength(1);
    expect(browse.closeCalls).toHaveLength(0);
    expect(sync.current).toBeNull();
    expect(sync.observing).toBeNull();
    expect(sync.snapshot).toBeNull();
    expect(sync.ready).toBeNull();
    expect(sync.details).toEqual([]);
    expect(sync.agents).toEqual([]);
    expect(sync.connected).toBe(0);
    expect(sync.online).toBe(true);

    browse.frame({
      type: "sessions",
      sessions: [summary("s1"), summary("s2")],
    });
    expect(sync.sessions).toHaveLength(2);
    expect(sync.online).toBe(true);
  });

  it("observe uses Preview frames as full replacements", () => {
    const sync = createSync();
    sync.observe("s1", "alpha");
    const view = viewSocket();
    expect(view.url).toBe(
      wsUrl("/api/v1/ws", { session: "s1", agent: "alpha" }),
    );
    view.open();

    view.frame({
      type: "preview",
      snapshot: snapshot("agent-key", 8, [turn("a")]),
      rows: [detail("a", "one")],
    });
    expect(sync.current).toBe("s1");
    expect(sync.observing).toBe("alpha");
    expect(sync.snapshot?.seq).toBe(8);
    expect(sync.details.map((row) => row.text)).toEqual(["one"]);

    view.frame({
      type: "preview",
      snapshot: snapshot("agent-key", 9, [turn("a", { output: "updated" })]),
      rows: [detail("a", "two")],
    });
    expect(sync.snapshot?.seq).toBe(9);
    expect(sync.snapshot?.turns[0].output).toBe("updated");
    expect(sync.details.map((row) => row.text)).toEqual(["two"]);
    sync.observe("s1", "beta");
    view.frame({
      type: "preview",
      snapshot: snapshot("agent-key", 10, [turn("old")]),
    });
    expect(sync.snapshot).toBeNull();
    expect(sync.details).toEqual([]);
    sync.watch("");
    expect(sync.observing).toBeNull();
  });

  it("restores snapshot initial details when re-entering a session", () => {
    const sync = createSync();
    sync.start();
    browseSocket().open();

    sync.watch("s1");
    let view = viewSocket();
    view.open();
    view.frame({
      type: "snapshot",
      session: snapshot("s1", 4, [turn("t1")]),
    });
    view.frame({
      type: "details",
      session: "s1",
      reset: true,
      rows: [detail("t1", "thinking"), detail("t1", "call")],
    });
    expect(sync.details.map((row) => row.text)).toEqual(["thinking", "call"]);

    sync.watch("s2");
    view = viewSocket();
    view.open();
    view.frame({ type: "snapshot", session: snapshot("s2", 1, []) });
    expect(sync.details).toEqual([]);

    sync.watch("s1");
    view = viewSocket();
    view.open();
    view.frame({
      type: "snapshot",
      session: snapshot("s1", 5, [turn("t1")]),
    });
    expect(sync.details).toEqual([]);
    view.frame({
      type: "details",
      session: "s1",
      reset: true,
      rows: [detail("t1", "thinking"), detail("t1", "call")],
    });
    expect(sync.details.map((row) => row.text)).toEqual(["thinking", "call"]);
  });

  it("stops reconnect after a Closing frame until explicitly watched again", () => {
    const sync = createSync();
    sync.watch("s1");
    const first = viewSocket();
    first.open();
    first.frame({ type: "closing" });
    expect(first.closeCalls).toHaveLength(1);
    expect(sync.online).toBe(false);

    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(1);

    sync.watch("s1");
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(viewSocket().url).toBe(wsUrl("/api/v1/ws", { session: "s1" }));
  });

  it("stop closes both sockets, stops timers, and start resumes", () => {
    const sync = createSync();
    sync.start();
    const browse = browseSocket();
    browse.open();
    sync.watch("s1");
    const view = viewSocket();
    view.open();

    sync.stop();
    expect(browse.closeCalls).toHaveLength(1);
    expect(view.closeCalls).toHaveLength(1);
    expect(sync.online).toBe(false);
    expect(sync.connected).toBe(0);

    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(2);
    expect(browse.sent).toEqual([]);
    expect(view.sent).toEqual([]);

    sync.start();
    expect(MockWebSocket.instances).toHaveLength(4);
    expect(
      MockWebSocket.instances.filter((item) => sessionIdFrom(item) === null)
        .length,
    ).toBe(2);
    expect(
      MockWebSocket.instances.filter((item) => sessionIdFrom(item) === "s1")
        .length,
    ).toBe(2);
  });
});

describe("authentication", () => {
  it("dispatches xh-logout on WS close 4401 and does not reconnect", () => {
    const logout = vi.fn();
    windowStub.addEventListener("xh-logout", logout);
    const sync = createSync();
    sync.start();
    const browse = browseSocket();
    browse.open();
    sync.watch("s1");
    const view = viewSocket();
    view.open();

    view.serverClose(4401);
    expect(logout).toHaveBeenCalledTimes(1);
    expect(browse.closeCalls.length).toBeGreaterThan(0);
    expect(sync.online).toBe(false);

    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(2);
  });

  it("probes /api/v1/me after a 1006 close and stops on 401", async () => {
    const logout = vi.fn();
    windowStub.addEventListener("xh-logout", logout);
    fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/api/v1/me"))
        return jsonResponse(401, { message: "unauthorized" });
      return jsonResponse(404, { message: "not found" });
    });
    const sync = createSync();
    sync.start();
    const browse = browseSocket();
    browse.open();
    browse.serverClose(1006);

    await Promise.resolve();
    await Promise.resolve();
    expect(fetchMock).toHaveBeenCalledWith(
      `${ORIGIN}/api/v1/me`,
      expect.objectContaining({ method: "GET", credentials: "same-origin" }),
    );
    expect(logout).toHaveBeenCalledTimes(1);
    expect(sync.online).toBe(false);

    vi.advanceTimersByTime(60_000);
    expect(MockWebSocket.instances).toHaveLength(1);
  });
});

describe("rpc and pagination", () => {
  it("posts protocol requests with X-XH and returns Reply JSON", async () => {
    fetchMock.mockResolvedValueOnce(
      jsonResponse(200, { type: "created", session: "new" }),
    );
    const reply = await rpc<{ type: string; session: string }>({
      op: "create",
      session: "new",
    });
    expect(reply).toEqual({ type: "created", session: "new" });
    expect(fetchMock).toHaveBeenCalledWith(
      `${ORIGIN}/api/v1/rpc`,
      expect.objectContaining({
        method: "POST",
        credentials: "same-origin",
        headers: { "Content-Type": "application/json", "X-XH": "1" },
        body: JSON.stringify({ op: "create", session: "new" }),
      }),
    );
  });

  it("throws the server error message and handles {message} bodies and 401", async () => {
    const logout = vi.fn();
    windowStub.addEventListener("xh-logout", logout);
    fetchMock
      .mockResolvedValueOnce(jsonResponse(400, { message: "bad request" }))
      .mockResolvedValueOnce(
        jsonResponse(200, { message: "application error" }),
      )
      .mockResolvedValueOnce(jsonResponse(401, { message: "expired" }));

    await expect(rpc({ op: "x" })).rejects.toThrow("bad request");
    await expect(rpc({ op: "x" })).rejects.toThrow("application error");
    await expect(rpc({ op: "x" })).rejects.toThrow("expired");
    expect(logout).toHaveBeenCalledTimes(1);
  });

  it("older() loads one page before the first turn, dedupes, and stops at the end", async () => {
    fetchMock.mockImplementation(
      async (input: RequestInfo | URL, init?: RequestInit) => {
        const url = String(input);
        if (url.endsWith("/api/v1/me")) return jsonResponse(200, {});
        if (url.endsWith("/api/v1/rpc")) {
          const body = JSON.parse(String(init?.body));
          if (body.op !== "history") throw new Error("unexpected op");
          if (body.before === "t2") {
            return jsonResponse(200, {
              type: "history",
              session: "s1",
              turns: [turn("t0"), turn("t1"), turn("t2")],
            });
          }
          return jsonResponse(200, {
            type: "history",
            session: "s1",
            turns: [],
          });
        }
        return jsonResponse(404, {});
      },
    );

    const sync = createSync();
    sync.watch("s1");
    const view = viewSocket();
    view.open();
    view.frame({
      type: "snapshot",
      session: snapshot("s1", 20, [turn("t2"), turn("t3")]),
    });
    view.frame(ready("s1", 20));
    expect(sync.hasOlder).toBe(true);

    await sync.older();
    expect(sync.loadingOlder).toBe(false);
    expect(sync.hasOlder).toBe(true);
    expect(sync.snapshot?.turns.map((item) => item.id)).toEqual([
      "t0",
      "t1",
      "t2",
      "t3",
    ]);

    const rpcCall = fetchMock.mock.calls.find(([url]) =>
      String(url).endsWith("/api/v1/rpc"),
    );
    expect(rpcCall).toBeDefined();
    expect(rpcCall?.[1]).toMatchObject({
      method: "POST",
      headers: { "Content-Type": "application/json", "X-XH": "1" },
    });
    expect(JSON.parse(String((rpcCall?.[1] as RequestInit).body))).toEqual({
      op: "history",
      session: "s1",
      before: "t2",
    });

    // Next page is empty: the cursor has reached the end.
    await sync.older();
    expect(sync.hasOlder).toBe(false);
    expect(sync.snapshot?.turns.map((item) => item.id)).toEqual([
      "t0",
      "t1",
      "t2",
      "t3",
    ]);

    const callsBefore = fetchMock.mock.calls.length;
    await sync.older();
    expect(fetchMock.mock.calls.length).toBe(callsBefore);
  });

  it("older() reports errors without throwing while watching and observing", async () => {
    fetchMock.mockImplementation(async (input: RequestInfo | URL) => {
      const url = String(input);
      if (url.endsWith("/api/v1/me")) return jsonResponse(200, {});
      return jsonResponse(500, { message: "history failed" });
    });
    const sync = createSync();
    sync.watch("s1");
    const view = viewSocket();
    view.open();
    view.frame({ type: "snapshot", session: snapshot("s1", 3, [turn("a")]) });

    await sync.older();
    expect(sync.error).toBe("history failed");
    expect(sync.loadingOlder).toBe(false);
    expect(sync.snapshot?.turns.map((item) => item.id)).toEqual(["a"]);

    sync.observe("s1", "agent");
    const observe = viewSocket();
    observe.open();
    observe.frame({
      type: "preview",
      snapshot: snapshot("aid-1", 4, [turn("a"), turn("b")]),
      rows: [],
    });
    sync.error = null;
    const calls = fetchMock.mock.calls.length;
    await sync.older();
    expect(fetchMock.mock.calls.length).toBe(calls + 1);
    const body = JSON.parse(
      String(fetchMock.mock.calls[calls]?.[1]?.body ?? "{}"),
    );
    expect(body).toEqual({
      op: "history",
      session: "s1",
      agent: "agent",
      before: "a",
    });
    expect(sync.error).toBe("history failed");
    expect(sync.loadingOlder).toBe(false);
  });
});
