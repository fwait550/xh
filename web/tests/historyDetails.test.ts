import { describe, expect, it, vi } from "vitest";
import {
  DetailBook,
  MAX_DETAIL_TURNS,
  chunkTurnIds,
  focusKey,
  requestDetails,
  sanitizeDetailRow,
  uniqueTurnIds,
  type DetailContext,
  type DetailRequester,
} from "../src/historyDetails";
import type { Detail, DetailKind } from "../src/sync";

function row(turn: string, kind: DetailKind = "Thinking", text = "summary") {
  return { at: { offset: 1, seq: 2 }, turn, kind, text };
}

function reply(session: string, rows: unknown[]) {
  return { type: "details", session, reset: false, rows };
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

describe("detail helpers", () => {
  it("dedupes and chunks turn IDs without exceeding the rpc limit", () => {
    expect(uniqueTurnIds([" t2 ", "t1", "", "t2", "t1"])).toEqual(["t2", "t1"]);
    const many = Array.from({ length: 70 }, (_, i) => `t${i}`);
    const chunks = chunkTurnIds(many);
    expect(chunks.map((chunk) => chunk.length)).toEqual([64, 6]);
    expect(chunks.flat()).toEqual(many);
    expect(chunkTurnIds(["a", "b"], 999)).toEqual([["a", "b"]]);
  });

  it("maps tool focus to one shared slot and keeps thinking separate", () => {
    expect(focusKey("Thinking")).toBe("thinking");
    expect(focusKey({ Call: 3 })).toBe("tool:3");
    expect(focusKey({ Result: 3 })).toBe("tool:3");
  });

  it("drops opaque thinking data and keeps only published fields", () => {
    const thinking = sanitizeDetailRow({
      turn: "t1",
      kind: "Thinking",
      text: "public summary",
      at: { offset: 4, seq: 9, extra: "x" },
      preview: { secret: true },
      thinking: "opaque reasoning",
      reasoning: "opaque reasoning",
      encrypted_content: "ciphertext",
      signature: "sig",
      started_ms: 10,
      elapsed_ms: 5,
    });
    expect(thinking).toEqual({
      at: { offset: 4, seq: 9 },
      turn: "t1",
      kind: "Thinking",
      text: "public summary",
      started_ms: 10,
      elapsed_ms: 5,
    });
    expect(thinking).not.toHaveProperty("thinking");
    expect(thinking).not.toHaveProperty("preview");

    const call = sanitizeDetailRow({
      turn: "t1",
      kind: { Call: 2 },
      text: '{"path":"a"}',
      preview: { kind: "diff" },
      input: { secret: "raw" },
      output: "raw",
      raw: { model: "x" },
      thinking: "opaque",
    });
    expect(call).toEqual({
      at: { offset: 0, seq: 0 },
      turn: "t1",
      kind: { Call: 2 },
      text: '{"path":"a"}',
      preview: { kind: "diff" },
    });
    expect(
      sanitizeDetailRow({ turn: "t1", kind: { Call: -1 }, text: "x" }),
    ).toBeNull();
    expect(
      sanitizeDetailRow({
        turn: "t1",
        kind: { Call: 1, Result: 1 },
        text: "x",
      }),
    ).toBeNull();
    expect(sanitizeDetailRow({ turn: "t1", kind: "Thinking" })).toBeNull();
  });

  it("requests details with the expected rpc shape and validates replies", async () => {
    const requester = vi.fn(async () => reply("s1", [row("t1")]));
    const rows = await requestDetails(
      { session: "s1", agent: "a1", turns: ["t1", "t1"], focus: { Call: 0 } },
      requester as DetailRequester,
    );
    expect(requester).toHaveBeenCalledWith({
      op: "details",
      session: "s1",
      agent: "a1",
      turns: ["t1"],
      focus: { Call: 0 },
    });
    expect(rows).toHaveLength(1);
    expect(rows[0].text).toBe("summary");

    const noAgent = vi.fn(async (_request: unknown) =>
      reply("s1", [row("t1"), row("other")]),
    );
    const filtered = await requestDetails(
      { session: "s1", turns: ["t1"] },
      noAgent as DetailRequester,
    );
    expect(noAgent.mock.calls[0][0]).not.toHaveProperty("agent");
    expect(filtered.map((item) => item.turn)).toEqual(["t1"]);
  });

  it("rejects invalid rpc requests and replies", async () => {
    await expect(
      requestDetails({ session: "s1", turns: [] }, vi.fn() as DetailRequester),
    ).rejects.toThrow();
    await expect(
      requestDetails(
        {
          session: "s1",
          turns: Array.from(
            { length: MAX_DETAIL_TURNS + 1 },
            (_, i) => `t${i}`,
          ),
        },
        vi.fn() as DetailRequester,
      ),
    ).rejects.toThrow();
    await expect(
      requestDetails(
        { session: "s1", turns: ["t1"] },
        vi.fn(async () => reply("s2", [])) as DetailRequester,
      ),
    ).rejects.toThrow();
    await expect(
      requestDetails(
        { session: "s1", turns: ["t1"] },
        vi.fn(async () => ({
          ...reply("s1", []),
          reset: true,
        })) as DetailRequester,
      ),
    ).rejects.toThrow();
    await expect(
      requestDetails(
        { session: "s1", turns: ["t1"] },
        vi.fn(async () => ({
          ...reply("s1", []),
          type: "snapshot",
        })) as DetailRequester,
      ),
    ).rejects.toThrow();
  });
});

describe("DetailBook", () => {
  it("batch-loads only turns with missing details and dedupes requests", async () => {
    const context: DetailContext = { session: "s1", agent: "a1", revision: 0 };
    const rowsFor: Record<string, Detail[]> = {
      t1: [row("t1")],
      t3: [row("t3", { Call: 0 }, "{}")],
    };
    const requester = vi.fn(async (request: any) => {
      const rows = request.turns.flatMap((turn: string) => rowsFor[turn] ?? []);
      return reply(request.session, rows);
    });
    const updates: Detail[][] = [];
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
      onChange: (rows) => updates.push(rows),
    });
    await book.ensureTurns(["t1", "t2", "t3"], (turn) => turn === "t2");
    expect(requester).toHaveBeenCalledTimes(1);
    expect(requester.mock.calls[0][0]).toEqual({
      op: "details",
      session: "s1",
      agent: "a1",
      turns: ["t1", "t3"],
    });
    expect(book.currentRows.map((item) => item.turn)).toEqual(["t1", "t3"]);
    expect(updates).toHaveLength(1);

    await book.ensureTurns(["t1", "t2", "t3"], () => false);
    expect(requester).toHaveBeenCalledTimes(2);
    expect(requester.mock.calls[1][0].turns).toEqual(["t2"]);
  });

  it("splits large loaded pages into chunks of at most 64 turns", async () => {
    const context: DetailContext = { session: "s1", revision: 0 };
    const requester = vi.fn(async (request: any) => reply(request.session, []));
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
    });
    const turns = Array.from({ length: 65 }, (_, i) => `t${i}`);
    await book.ensureTurns(turns, () => false);
    expect(requester).toHaveBeenCalledTimes(2);
    expect(
      requester.mock.calls.map((call: any) => call[0].turns.length),
    ).toEqual([64, 1]);
  });

  it("does not duplicate in-flight batch or focus requests", async () => {
    const context: DetailContext = { session: "s1", revision: 0 };
    const pending = deferred<any>();
    const requester = vi.fn(() => pending.promise);
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
    });
    const first = book.ensureTurns(["t1"], () => false);
    const second = book.ensureTurns(["t1"], () => false);
    expect(requester).toHaveBeenCalledTimes(1);
    pending.resolve(reply("s1", [row("t1")]));
    await Promise.all([first, second]);
    expect(book.currentRows).toHaveLength(1);
  });

  it("allows retrying after a failed batch request", async () => {
    const context: DetailContext = { session: "s1", revision: 0 };
    const requester = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValue(reply("s1", [row("t1")]));
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
    });
    await expect(
      book.ensureTurns(["t1"], () => false),
    ).resolves.toBeUndefined();
    expect(book.currentRows).toHaveLength(0);
    await book.ensureTurns(["t1"], () => false);
    expect(requester).toHaveBeenCalledTimes(2);
    expect(book.currentRows).toHaveLength(1);
  });

  it("discards stale batch replies after live reset, reconnect or switch", async () => {
    const context: DetailContext = { session: "s1", agent: "a1", revision: 0 };
    const first = deferred<any>();
    const requester = vi
      .fn()
      .mockImplementationOnce(() => first.promise)
      .mockResolvedValue(reply("s1", [row("t1", "Thinking", "fresh")]));
    const updates: Detail[][] = [];
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
      onChange: (rows) => updates.push(rows),
    });
    const stale = book.ensureTurns(["t1"], () => false);
    context.revision = 1;
    await book.ensureTurns(["t1"], () => false);
    expect(book.currentRows.map((item) => item.text)).toEqual(["fresh"]);
    first.resolve(reply("s1", [row("t1", "Thinking", "stale")]));
    await stale;
    expect(book.currentRows.map((item) => item.text)).toEqual(["fresh"]);
    expect(updates.at(-1)?.map((item) => item.text)).toEqual(["fresh"]);

    const agentPending = deferred<any>();
    requester.mockImplementationOnce(() => agentPending.promise);
    const onOldAgent = book.ensureTurns(["t2"], () => false);
    context.agent = "a2";
    book.refreshNow();
    expect(book.currentRows).toEqual([]);
    agentPending.resolve(reply("s1", [row("t2", "Thinking", "wrong agent")]));
    await onOldAgent;
    expect(book.currentRows).toEqual([]);
  });

  it("fetches focused tool or thinking details once and retries only failures", async () => {
    const context: DetailContext = { session: "s1", revision: 0 };
    const requester = vi
      .fn()
      .mockRejectedValueOnce(new Error("offline"))
      .mockResolvedValueOnce(reply("s1", [row("t1", { Call: 2 }, "args")]))
      .mockResolvedValueOnce(reply("s1", [row("t1", "Thinking", "summary")]))
      .mockResolvedValueOnce(reply("s1", [row("t2", { Result: 0 }, "")]));
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
    });
    await book.ensureFocus("t1", { Call: 2 });
    expect(book.currentRows).toHaveLength(0);
    await book.ensureFocus("t1", { Call: 2 });
    expect(requester).toHaveBeenLastCalledWith({
      op: "details",
      session: "s1",
      turns: ["t1"],
      focus: { Call: 2 },
    });
    expect(book.currentRows.map((item) => item.kind)).toEqual([{ Call: 2 }]);

    await book.ensureFocus("t1", { Result: 2 });
    expect(requester).toHaveBeenCalledTimes(2);

    await book.ensureFocus("t1", "Thinking");
    expect(requester).toHaveBeenCalledTimes(3);
    await book.ensureFocus("t1", "Thinking");
    expect(requester).toHaveBeenCalledTimes(3);

    await book.ensureFocus("t2", { Result: 0 });
    await book.ensureFocus("t2", { Result: 0 });
    expect(requester).toHaveBeenCalledTimes(4);
  });

  it("discards stale focus replies when the view changes", async () => {
    const context: DetailContext = { session: "s1", agent: "a1", revision: 0 };
    const pending = deferred<any>();
    const requester = vi.fn(() => pending.promise);
    const book = new DetailBook({
      context: () => context,
      requester: requester as DetailRequester,
    });
    const task = book.ensureFocus("t1", "Thinking");
    context.session = "s2";
    pending.resolve(reply("s1", [row("t1")]));
    await task;
    expect(book.currentRows).toEqual([]);
  });
});
