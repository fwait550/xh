import { afterEach, expect, it, vi } from "vitest";
import { applyEvent, useSync, type Snapshot } from "./sync";

function makeSnapshot(): Snapshot {
  return {
    id: "s1",
    title: "Test",
    seq: 0,
    turns: [],
  };
}

it("tracks steering on queued turns and removes it on guided or clears on finished", () => {
  const snapshot = makeSnapshot();

  expect(
    applyEvent(snapshot, {
      seq: 1,
      kind: "queued",
      id: "t1",
      prompt: "first",
    }),
  ).toBe(true);
  expect(snapshot.turns[0].steering).toBeUndefined();

  expect(applyEvent(snapshot, { seq: 2, kind: "started", id: "t1" })).toBe(
    true,
  );
  expect(snapshot.turns[0].status).toBe("running");

  expect(
    applyEvent(snapshot, {
      seq: 3,
      kind: "queued",
      id: "s1",
      prompt: "absorbed steer",
      steering: true,
    }),
  ).toBe(true);
  expect(
    applyEvent(snapshot, {
      seq: 4,
      kind: "queued",
      id: "s2",
      prompt: "pending steer",
      steering: true,
    }),
  ).toBe(true);
  expect(
    applyEvent(snapshot, {
      seq: 5,
      kind: "queued",
      id: "q1",
      prompt: "plain queue",
    }),
  ).toBe(true);

  expect(snapshot.turns[1].steering).toBe(true);
  expect(snapshot.turns[2].steering).toBe(true);
  expect(snapshot.turns[3].steering).toBeUndefined();

  expect(
    applyEvent(snapshot, {
      seq: 6,
      kind: "guided",
      id: "t1",
      input: {
        id: "s1",
        prompt: "absorbed steer",
        at: { offset: 0, seq: 5 },
      },
    }),
  ).toBe(true);
  expect(snapshot.turns.map((turn) => turn.id)).toEqual(["t1", "s2", "q1"]);
  expect(snapshot.turns[0].guidance).toHaveLength(1);
  expect(snapshot.turns[1].steering).toBe(true);

  expect(
    applyEvent(snapshot, {
      seq: 7,
      kind: "finished",
      id: "t1",
      status: "completed",
    }),
  ).toBe(true);
  expect(snapshot.turns[0].steering).toBeUndefined();
  expect(snapshot.turns[1].status).toBe("queued");
  expect(snapshot.turns[1].steering).toBeUndefined();
  expect(snapshot.turns[2].steering).toBeUndefined();
});

it("clears steering when a queued steering turn starts directly", () => {
  const snapshot = makeSnapshot();

  expect(
    applyEvent(snapshot, {
      seq: 1,
      kind: "queued",
      id: "s1",
      prompt: "steer",
      steering: true,
    }),
  ).toBe(true);
  expect(snapshot.turns[0].steering).toBe(true);

  expect(applyEvent(snapshot, { seq: 2, kind: "started", id: "s1" })).toBe(
    true,
  );
  expect(snapshot.turns[0].status).toBe("running");
  expect(snapshot.turns[0].steering).toBeUndefined();
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

it("preserves structured agent targeting on queued turns", () => {
  const snapshot = makeSnapshot();

  expect(
    applyEvent(snapshot, {
      seq: 1,
      kind: "queued",
      id: "a1",
      agent: "worker",
      prompt: "inspect logs",
    }),
  ).toBe(true);
  expect(snapshot.turns[0].agent).toBe("worker");
  expect(snapshot.turns[0].prompt).toBe("inspect logs");
});

it("paginates older history while observing a subagent", async () => {
  const sockets: FakeSocket[] = [];
  class FakeSocket {
    url: string;
    onopen: (() => void) | null = null;
    onmessage: ((event: { data: string }) => void) | null = null;
    onerror: (() => void) | null = null;
    onclose: ((event: { code: number }) => void) | null = null;
    constructor(url: string) {
      this.url = url;
      sockets.push(this);
    }
    send() {}
    close() {}
  }
  vi.stubGlobal("WebSocket", FakeSocket);

  const requests: unknown[] = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (_url: string, init?: { body?: string }) => {
      const body = init?.body ? JSON.parse(init.body) : null;
      requests.push(body);
      const turns =
        body?.before === "aid-1-1"
          ? [
              {
                id: "aid-1-0",
                prompt: "older task",
                output: "older answer",
                status: "completed",
              },
            ]
          : [];
      return {
        ok: true,
        status: 200,
        text: async () =>
          JSON.stringify({ type: "history", session: "s1", turns }),
      };
    }),
  );

  const sync = useSync();
  sync.observe("s1", "worker");
  const ws = sockets[0];
  expect(ws).toBeDefined();
  ws.onopen?.();
  ws.onmessage?.({
    data: JSON.stringify({
      type: "preview",
      snapshot: {
        id: "aid-1",
        title: "",
        seq: 0,
        turns: [
          {
            id: "aid-1-1",
            prompt: "latest task",
            output: "latest answer",
            status: "completed",
          },
        ],
      },
      rows: [],
    }),
  });

  expect(sync.observing).toBe("worker");
  expect(sync.hasOlder).toBe(true);

  await sync.older();
  expect(requests).toEqual([
    { op: "history", session: "s1", agent: "worker", before: "aid-1-1" },
  ]);
  expect(sync.snapshot?.turns.map((turn) => turn.id)).toEqual([
    "aid-1-0",
    "aid-1-1",
  ]);
  expect(sync.hasOlder).toBe(true);

  await sync.older();
  expect(sync.hasOlder).toBe(false);
  sync.stop();
});
