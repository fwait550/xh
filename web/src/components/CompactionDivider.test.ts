import { createSSRApp, h } from "vue";
import { renderToString } from "vue/server-renderer";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import CompactionDivider, {
  compactionCoverage,
  compactionKindLabel,
  compactionScrollTarget,
  compactionTokenEstimate,
  createCompactionSummary,
} from "./CompactionDivider.vue";
import Timeline from "../Timeline.vue";
import { locale } from "../i18n";
import type { CompactionMarker } from "../sync";

const initialLocale = locale.value;

beforeEach(() => {
  locale.value = "en";
});

afterEach(() => {
  locale.value = initialLocale;
  vi.restoreAllMocks();
});

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function renderComponent(marker: CompactionMarker, session = "s1") {
  return renderToString(
    createSSRApp({
      render: () => h(CompactionDivider, { marker, session }),
    }),
  );
}

const marker: CompactionMarker = {
  id: "m1",
  turn: "t1",
  kind: "manual",
  covered_turns: 3,
  covered_steps: 5,
  before_tokens: 12500,
  after_tokens: 4200,
};

describe("CompactionDivider formatting", () => {
  it("formats kind, coverage, and tokens in both locales", () => {
    expect(compactionKindLabel("manual")).toBe("Manual");
    expect(compactionKindLabel("auto")).toBe("Automatic");
    expect(compactionKindLabel("rolling")).toBe("Rolling");
    expect(compactionKindLabel("legacy")).toBe("Legacy");
    expect(compactionCoverage(marker)).toBe("3 turns · 5 steps");
    expect(compactionTokenEstimate(marker)).toBe(
      "~12.5k → ~4.2k tokens (−66%)",
    );
    const estimate = (before_tokens: number, after_tokens?: number) =>
      compactionTokenEstimate({ ...marker, before_tokens, after_tokens });
    expect(estimate(100, 120)).toBe("~100 → ~120 tokens (+20%)");
    expect(estimate(100, 100)).toBe("~100 → ~100 tokens");
    expect(estimate(0, 100)).toBe("~0 → ~100 tokens");
    expect(estimate(1000, 996)).toBe("~1.0k → ~996 tokens");
    expect(estimate(1000, 1)).toBe("~1.0k → ~1 tokens");
    expect(estimate(1000, 0)).toBe("~1.0k → ~0 tokens (−100%)");
    expect(estimate(100, 200)).toBe("~100 → ~200 tokens (+100%)");
    expect(estimate(10000, 19960)).toBe("~10.0k → ~20.0k tokens");
    expect(estimate(1000)).toBe("~1.0k tokens before");
    expect(compactionTokenEstimate({ id: "m", turn: "t", kind: "auto" })).toBe(
      "",
    );

    locale.value = "zh-CN";
    expect(compactionKindLabel("manual")).toBe("手动");
    expect(compactionKindLabel("auto")).toBe("自动");
    expect(
      compactionCoverage({ ...marker, covered_turns: 1, covered_steps: 1 }),
    ).toBe("1 轮 · 1 步");
    expect(compactionTokenEstimate(marker)).toBe(
      "约 12.5k → 4.2k 个 Token (−66%)",
    );
  });

  it("reveals a summary bottom only when it overflows below, keeping the head visible", () => {
    const base = {
      headTop: 300,
      scrollerTop: 100,
      scrollerBottom: 500,
      scrollTop: 0,
      scrollHeight: 1200,
      clientHeight: 400,
    };
    expect(compactionScrollTarget({ ...base, contentBottom: 450 })).toBeNull();
    expect(compactionScrollTarget({ ...base, contentBottom: 550 })).toBe(62);
    expect(compactionScrollTarget({ ...base, contentBottom: 900 })).toBe(188);
    expect(
      compactionScrollTarget({
        ...base,
        scrollTop: 400,
        scrollHeight: 800,
        contentBottom: 1200,
      }),
    ).toBe(400);
  });
});

describe("CompactionDivider rendering", () => {
  it("renders a collapsed low-noise divider button by default", async () => {
    const html = await renderComponent(marker);
    expect(html).toContain("Context compacted");
    expect(html).toContain("Manual");
    expect(html).toContain("3 turns · 5 steps");
    expect(html).toContain("~12.5k → ~4.2k tokens (−66%)");
    expect(html).toContain('aria-expanded="false"');
    expect(html).toContain('class="compaction-head"');
    expect(html).not.toContain('class="compaction-panel"');
    expect(html).not.toContain('role="region"');
    expect(html).not.toContain("Loading summary");
  });
});

describe("compaction summary state", () => {
  it("loads lazily, caches, collapses, and reopens without another RPC", async () => {
    const call = vi.fn(async (request: any) => ({
      type: "compaction_summary",
      session: request.session,
      id: request.id,
      summary: "cached\nsummary",
    }));
    const state = createCompactionSummary(
      () => ({ session: "s1", id: "m1" }),
      call,
    );
    expect(state.open.value).toBe(false);
    expect(call).not.toHaveBeenCalled();

    await state.toggle();
    expect(call).toHaveBeenCalledWith({
      op: "compaction_summary",
      session: "s1",
      id: "m1",
    });
    expect(state.open.value).toBe(true);
    expect(state.summary.value).toBe("cached\nsummary");

    await state.toggle();
    expect(state.open.value).toBe(false);
    await state.toggle();
    expect(state.open.value).toBe(true);
    expect(call).toHaveBeenCalledTimes(1);
  });

  it("shows loading, reports errors, retries, and rejects malformed replies", async () => {
    const pending = deferred<unknown>();
    const state = createCompactionSummary(
      () => ({ session: "s1", id: "m1" }),
      () => pending.promise,
    );
    const request = state.toggle();
    expect(state.loading.value).toBe(true);
    pending.resolve({
      type: "compaction_summary",
      session: "s1",
      id: "m1",
      summary: "done",
    });
    await request;
    expect(state.summary.value).toBe("done");

    let attempts = 0;
    const failing = createCompactionSummary(
      () => ({ session: "s1", id: "m1" }),
      async (request) => {
        attempts++;
        if (attempts === 1) throw new Error("server unavailable");
        if (attempts === 2) {
          return {
            type: "compaction_summary",
            session: "x",
            id: request.id,
            summary: "bad",
          };
        }
        return {
          type: "compaction_summary",
          session: request.session,
          id: request.id,
          summary: "ok",
        };
      },
    );
    await failing.toggle();
    expect(failing.error.value).toBe("server unavailable");
    await failing.retry();
    expect(failing.error.value).toBe("Could not load compaction summary");
    await failing.retry();
    expect(failing.error.value).toBe("");
    expect(failing.summary.value).toBe("ok");
  });

  it("drops stale responses after switching session or branch", async () => {
    const first = deferred<any>();
    const second = deferred<any>();
    let current = { session: "s1", id: "m1" };
    let calls = 0;
    const state = createCompactionSummary(
      () => current,
      () => (++calls === 1 ? first.promise : second.promise),
    );
    const firstToggle = state.toggle();
    current = { session: "s2", id: "m1" };
    state.reset();
    const secondToggle = state.toggle();
    first.resolve({
      type: "compaction_summary",
      session: "s1",
      id: "m1",
      summary: "stale",
    });
    await firstToggle;
    expect(state.summary.value).toBeNull();
    second.resolve({
      type: "compaction_summary",
      session: "s2",
      id: "m1",
      summary: "fresh",
    });
    await secondToggle;
    expect(state.summary.value).toBe("fresh");
  });
});

describe("Timeline compaction markers", () => {
  function sync(observing: string | null = null) {
    return {
      snapshot: {
        id: "s1",
        title: "Session",
        seq: 4,
        turns: [
          {
            id: "t1",
            prompt: "first prompt",
            output: "a",
            status: "completed",
          },
          {
            id: "t2",
            prompt: "second prompt",
            output: "b",
            status: "completed",
          },
          {
            id: "t3",
            prompt: "third prompt",
            output: "c",
            status: "completed",
          },
        ],
      },
      ready: null,
      details: [],
      agents: [],
      observing,
      connected: 0,
      hasOlder: false,
      compaction: {
        phase: "idle",
        percent: 0,
        automatic: false,
        markers: [
          {
            id: "m1",
            turn: "t1",
            kind: "auto",
            covered_turns: 2,
            covered_steps: 4,
          },
          {
            id: "m2",
            turn: "t1",
            kind: "manual",
            before_tokens: 12000,
            after_tokens: 3000,
          },
          { id: "m3", turn: "t2", kind: "rolling" },
        ],
      },
    };
  }

  function renderTimeline(observing: string | null = null) {
    return renderToString(
      createSSRApp({
        render: () =>
          h(Timeline, { sync: sync(observing) as any, view: false }),
      }),
    );
  }

  it("groups multiple markers at the end of each turn", async () => {
    const html = await renderTimeline();
    expect((html.match(/Context compacted/g) ?? []).length).toBe(3);
    const first = html.indexOf("first prompt");
    const auto = html.indexOf("Automatic");
    const manual = html.indexOf("Manual");
    const second = html.indexOf("second prompt");
    const rolling = html.indexOf("Rolling");
    const third = html.indexOf("third prompt");
    expect(first).toBeLessThan(auto);
    expect(auto).toBeLessThan(manual);
    expect(manual).toBeLessThan(second);
    expect(second).toBeLessThan(rolling);
    expect(rolling).toBeLessThan(third);
    expect(html.indexOf("Context compacted", third)).toBe(-1);
    expect(html).toContain("2 turns");
    expect(html).toContain("4 steps");
    expect(html).toContain("~12.0k → ~3.0k tokens");
  });

  it("hides markers in an observing child view", async () => {
    const html = await renderTimeline("worker");
    expect(html).toContain("first prompt");
    expect(html).not.toContain("Context compacted");
  });
});
