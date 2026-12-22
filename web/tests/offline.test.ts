import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Snapshot } from "../src/sync";
import { clearSnapshots, loadSnapshots, saveSnapshot } from "../src/offline";

class Req {
  result: unknown;
  error: Error | null = null;
  onsuccess: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onupgradeneeded: (() => void) | null = null;
  onblocked: (() => void) | null = null;
}

class Tx {
  queue: (() => void)[] = [];
  scheduled = false;
  error: Error | null = null;
  oncomplete: (() => void) | null = null;
  onerror: (() => void) | null = null;
  onabort: (() => void) | null = null;
  constructor(readonly data: Map<string, unknown>) {}
  push(fn: () => unknown, req: Req) {
    this.queue.push(() => {
      try {
        req.result = fn();
        req.onsuccess?.();
      } catch (error) {
        req.error = error as Error;
        req.onerror?.();
        this.error = req.error;
      }
    });
    this.schedule();
  }
  schedule() {
    if (this.scheduled) return;
    this.scheduled = true;
    queueMicrotask(() => {
      this.scheduled = false;
      this.queue.shift()?.();
      if (this.queue.length) this.schedule();
      else
        queueMicrotask(() => {
          if (this.queue.length) this.schedule();
          else if (this.error) this.onerror?.();
          else this.oncomplete?.();
        });
    });
  }
  objectStore() {
    const tx = this;
    const request = (fn: () => unknown) => {
      const req = new Req();
      tx.push(fn, req);
      return req;
    };
    return {
      getAll: () => request(() => [...tx.data.values()]),
      put: (value: { key: string }) =>
        request(() => tx.data.set(value.key, structuredClone(value))),
      delete: (key: string) => request(() => tx.data.delete(key)),
      clear: () => request(() => tx.data.clear()),
    };
  }
}

function makeIDB() {
  const data = new Map<string, unknown>();
  let exists = false;
  return {
    open() {
      const req = new Req();
      queueMicrotask(() => {
        req.result = {
          objectStoreNames: { contains: () => exists },
          createObjectStore: () => {
            exists = true;
          },
          transaction: () => new Tx(data),
          close: () => {},
        };
        if (!exists) req.onupgradeneeded?.();
        req.onsuccess?.();
      });
      return req;
    },
  };
}

function snap(id: string, seq = 1): Snapshot {
  return {
    id,
    title: `Session ${id}`,
    seq,
    turns: [
      {
        id: `t-${id}`,
        prompt: "prompt",
        output: "output",
        status: "completed",
      },
    ],
  };
}

beforeEach(() => {
  vi.stubGlobal("indexedDB", makeIDB());
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("offline snapshots", () => {
  it("strips images, details and thinking", async () => {
    const raw = {
      ...snap("s1", 2),
      details: [{ thinking: "secret details" }],
      thinking: "secret",
      images: ["data:image/png;base64,AAAA"],
      turns: [
        {
          id: "t1",
          prompt: "p",
          output: "o",
          status: "completed",
          thinking: "secret thinking",
          images: ["data:image/png;base64,AAAA"],
          preview: { image: { raster: "AAAA", mime: "image/png", bytes: 3 } },
          detail: { thinking: "secret" },
          tools: [
            {
              index: 0,
              name: "read",
              status: "done",
              at: { offset: 0, seq: 1 },
              details: [{ thinking: "secret" }],
            },
          ],
        },
      ],
    } as unknown as Snapshot;
    await saveSnapshot("device-1", raw);
    expect(await loadSnapshots()).toEqual([
      {
        id: "s1",
        title: "Session s1",
        seq: 2,
        turns: [
          {
            id: "t1",
            prompt: "p",
            output: "o",
            status: "completed",
            tools: [
              {
                index: 0,
                name: "read",
                status: "done",
                at: { offset: 0, seq: 1 },
              },
            ],
          },
        ],
      },
    ]);
  });

  it("bounds to ten newest and updates by device and session", async () => {
    for (let i = 0; i < 12; i++) await saveSnapshot("d", snap(`s${i}`, i));
    expect((await loadSnapshots()).map((row) => row.id)).toEqual([
      "s11",
      "s10",
      "s9",
      "s8",
      "s7",
      "s6",
      "s5",
      "s4",
      "s3",
      "s2",
    ]);
    await saveSnapshot("d", snap("s5", 99));
    const rows = await loadSnapshots();
    expect(rows).toHaveLength(10);
    expect(rows[0]).toMatchObject({ id: "s5", seq: 99 });
    await saveSnapshot("other", snap("s5", 100));
    expect(
      (await loadSnapshots()).filter((row) => row.id === "s5"),
    ).toHaveLength(2);
  });

  it("skips snapshots over 1MiB and clears history", async () => {
    const big = snap("big");
    big.turns[0].output = "x".repeat(1024 * 1024);
    await saveSnapshot("d", big);
    expect(await loadSnapshots()).toEqual([]);
    await saveSnapshot("d", snap("small"));
    expect((await loadSnapshots()).map((row) => row.id)).toEqual(["small"]);
    await clearSnapshots();
    expect(await loadSnapshots()).toEqual([]);
  });

  it("is a no-op without indexedDB", async () => {
    vi.stubGlobal("indexedDB", undefined);
    await expect(saveSnapshot("d", snap("s"))).resolves.toBeUndefined();
    await expect(loadSnapshots()).resolves.toEqual([]);
    await expect(clearSnapshots()).resolves.toBeUndefined();
  });
});
