import { describe, expect, it } from "vitest";
import type { AgentInfo } from "../src/sync";
import {
  agentDisplayName,
  agentDraftKey,
  agentElapsedMs,
  agentPhaseLabelKey,
  agentStateView,
  canMessageAgent,
  isAgentArchived,
  mainAgentState,
  mainAgentTurn,
  resolveSelectedAgent,
} from "../src/inspector/agents";

function agent(overrides: Partial<AgentInfo> = {}): AgentInfo {
  return {
    name: "worker",
    running: false,
    queued: 0,
    ...overrides,
  } as AgentInfo;
}

describe("archived agent identity", () => {
  it("keeps the protocol name for normal agents", () => {
    const info = agent({ name: "researcher" });
    expect(isAgentArchived(info)).toBe(false);
    expect(agentDisplayName(info)).toBe("researcher");
    expect(canMessageAgent(info)).toBe(true);
  });

  it("uses archived_name for display while keeping the archive name as id", () => {
    const info = agent({
      name: "archive-11111111-2222-3333-4444-555555555555",
      archived_name: "researcher",
    });
    expect(isAgentArchived(info)).toBe(true);
    expect(agentDisplayName(info)).toBe("researcher");
    expect(canMessageAgent(info)).toBe(false);
    expect(agentDisplayName(info)).not.toBe(info.name);
  });

  it("handles missing agents", () => {
    expect(isAgentArchived(null)).toBe(false);
    expect(canMessageAgent(undefined)).toBe(false);
  });

  it("follows an archived agent from its old name and keeps exact matches", () => {
    const archived = agent({
      name: "archive-abc",
      archived_name: "researcher",
    });
    const active = agent({ name: "researcher" });

    expect(resolveSelectedAgent([archived], "researcher")).toBe("archive-abc");
    expect(resolveSelectedAgent([archived], "archive-abc")).toBe("archive-abc");
    expect(resolveSelectedAgent([active, archived], "researcher")).toBe(
      "researcher",
    );
    expect(resolveSelectedAgent([archived], "missing")).toBe("");
    expect(resolveSelectedAgent([archived], "")).toBe("");
  });

  it("follows the newly added archive when same-named agents were closed before", () => {
    const oldArchive = agent({
      name: "archive-old",
      archived_name: "researcher",
      started_at_ms: 100,
    });
    const newArchive = agent({
      name: "archive-new",
      archived_name: "researcher",
      started_at_ms: 500,
    });
    const live = agent({ name: "researcher", started_at_ms: 500 });

    expect(
      resolveSelectedAgent([oldArchive, newArchive], "researcher", [
        oldArchive,
        live,
      ]),
    ).toBe("archive-new");
    expect(resolveSelectedAgent([oldArchive, newArchive], "researcher")).toBe(
      "archive-new",
    );
  });

  it("follows the same instance when an archived name is immediately reused", () => {
    const original = agent({ name: "reader", agent_id: "original" });
    const closed = {
      ...original,
      name: "archive-original",
      archived_name: "reader",
    };
    const replacement = { ...original, agent_id: "replacement" };
    expect(
      resolveSelectedAgent([replacement, closed], original.name, [original]),
    ).toBe(closed.name);
    expect(agentDraftKey(original)).toBe(
      agentDraftKey({ ...original, work_id: "later" }),
    );
    expect(agentDraftKey(original)).not.toBe(agentDraftKey(replacement));
  });

  it("keeps drafts tied to one agent instance instead of its name", () => {
    const first = agent({
      name: "worker",
      work_id: "work-1",
      started_at_ms: 100,
    });
    const sameTask = agent({
      name: "worker",
      work_id: "work-1",
      started_at_ms: 100,
    });
    const reopened = agent({
      name: "worker",
      work_id: "work-2",
      started_at_ms: 200,
    });
    const archived = agent({
      name: "archive-abc",
      archived_name: "worker",
      work_id: "work-1",
      started_at_ms: 100,
    });

    expect(agentDraftKey(first)).toBe(agentDraftKey(sameTask));
    expect(agentDraftKey(first)).not.toBe(agentDraftKey(reopened));
    expect(agentDraftKey(first)).not.toBe(agentDraftKey(archived));
    expect(agentDraftKey(null)).toBe("");
  });
});

describe("agent elapsed time", () => {
  it("times running agents from started_at_ms", () => {
    const info = agent({
      running: true,
      started_at_ms: 10_000,
      elapsed_ms: 99_999,
    });
    expect(agentElapsedMs(info, 12_500)).toBe(2_500);
    expect(agentElapsedMs(info, 9_000)).toBe(0);
  });

  it("requires started_at_ms while an agent is running", () => {
    expect(
      agentElapsedMs(agent({ running: true, elapsed_ms: 3_000 }), 9_000),
    ).toBeUndefined();
  });

  it("uses the final elapsed_ms once an agent is stopped or archived", () => {
    const info = agent({ running: false, elapsed_ms: 4_321 });
    expect(agentElapsedMs(info, 99_999)).toBe(4_321);
    expect(agentElapsedMs(agent({ running: false }), 99_999)).toBeUndefined();
    expect(agentElapsedMs(agent({ running: false, elapsed_ms: -5 }), 0)).toBe(
      0,
    );
    expect(
      agentElapsedMs(
        agent({
          name: "archive-abc",
          archived_name: "worker",
          running: true,
          started_at_ms: 1_000,
          elapsed_ms: 2_345,
        }),
        10_000,
      ),
    ).toBe(2_345);
  });
});

describe("agent state", () => {
  it("keeps archived agents read-only without replacing their final state", () => {
    const base = {
      name: "archive-abc",
      archived_name: "researcher",
    };
    expect(
      agentStateView(agent({ ...base, approval: { id: "ap" } as any })),
    ).toEqual({ key: "archived", labelKey: "Archived", tone: "muted" });
    expect(
      agentStateView(agent({ ...base, state: "completed" })),
    ).toMatchObject({ key: "completed", labelKey: "Completed" });
    expect(agentStateView(agent({ ...base, state: "failed" }))).toMatchObject({
      key: "failed",
      labelKey: "Failed",
      tone: "warn",
    });
    expect(
      agentStateView(agent({ ...base, state: "cancelled" })),
    ).toMatchObject({ key: "cancelled", labelKey: "Cancelled", tone: "warn" });
    expect(
      agentStateView(agent({ ...base, state: "interrupted" })),
    ).toMatchObject({
      key: "interrupted",
      labelKey: "Interrupted",
      tone: "warn",
    });
    expect(
      agentStateView(
        agent({
          ...base,
          running: true,
          state: "cancelled",
        }),
      ),
    ).toMatchObject({ key: "cancelled", labelKey: "Cancelled" });
  });

  it("maps live and terminal phase labels without losing failed or cancelled", () => {
    expect(agentPhaseLabelKey("waiting_for_approval")).toBe(
      "Awaiting approval",
    );
    expect(agentPhaseLabelKey("completed")).toBe("Completed");
    expect(agentPhaseLabelKey("failed")).toBe("Failed");
    expect(agentPhaseLabelKey("cancelled")).toBe("Cancelled");
    expect(agentPhaseLabelKey("interrupted")).toBe("Interrupted");
    expect(agentPhaseLabelKey("unknown")).toBe("");
    expect(agentPhaseLabelKey(null)).toBe("");
  });

  it("prioritizes approvals and reports live phases", () => {
    expect(agentStateView(agent({ approval: { id: "ap" } as any })).key).toBe(
      "approval",
    );
    expect(
      agentStateView(
        agent({
          running: true,
          progress: { phase: "calling_model" } as any,
        }),
      ),
    ).toMatchObject({ key: "calling_model", tone: "live" });
  });

  it("reports queued and ended states", () => {
    expect(agentStateView(agent({ queued: 2 })).key).toBe("queued");
    expect(agentStateView(agent({ state: "completed" }))).toMatchObject({
      key: "completed",
      labelKey: "Completed",
      tone: "muted",
    });
    expect(
      agentStateView(agent({ progress: { phase: "interrupted" } as any })),
    ).toMatchObject({ key: "interrupted", tone: "warn" });
  });
});

describe("main agent state", () => {
  it("uses Ready.running_started_at_ms while the turn is live", () => {
    const view = mainAgentState([{ status: "running" }], 10_000, 13_250);
    expect(view).toMatchObject({
      key: "running",
      labelKey: "Working",
      tone: "live",
      running: true,
      elapsedMs: 3_250,
    });
  });

  it("omits elapsed when no running start time is known yet", () => {
    const view = mainAgentState([{ status: "running" }], null, 13_250);
    expect(view.running).toBe(true);
    expect(view.elapsedMs).toBeUndefined();
  });

  it("uses the ended turn status and stats.elapsed_ms", () => {
    const view = mainAgentState(
      [
        {
          status: "completed",
          stats: { elapsed_ms: 5_400 },
        },
      ],
      null,
      99_000,
    );
    expect(view).toMatchObject({
      key: "completed",
      labelKey: "Completed",
      tone: "muted",
      running: false,
      elapsedMs: 5_400,
    });

    const failed = mainAgentState(
      [{ status: "failed", stats: { elapsed_ms: 700 } }],
      null,
      0,
    );
    expect(failed).toMatchObject({
      key: "failed",
      labelKey: "Failed",
      tone: "warn",
      elapsedMs: 700,
    });
  });

  it("prefers the latest ended turn and counts queued/steering turns", () => {
    const ended = mainAgentState(
      [
        { status: "completed", stats: { elapsed_ms: 100 } },
        { status: "interrupted", stats: { elapsed_ms: 900 } },
      ],
      null,
      0,
    );
    expect(ended).toMatchObject({ key: "interrupted", elapsedMs: 900 });

    const cancelled = mainAgentState(
      [
        { status: "cancelled", prompt: "actual", stats: { elapsed_ms: 4_200 } },
        { status: "cancelled", prompt: "queued" },
      ],
      null,
      0,
    );
    expect(cancelled).toMatchObject({
      key: "cancelled",
      labelKey: "Cancelled",
      elapsedMs: 4_200,
    });
    expect(
      mainAgentTurn([
        { status: "cancelled", prompt: "actual", stats: { elapsed_ms: 4_200 } },
        { status: "cancelled", prompt: "queued" },
      ]),
    ).toMatchObject({ prompt: "actual" });

    const queued = mainAgentState(
      [{ status: "queued" }, { status: "queued", steering: false }],
      null,
      0,
    );
    expect(queued).toMatchObject({
      key: "queued",
      queued: 2,
      steering: 0,
      running: false,
    });

    const steering = mainAgentState(
      [{ status: "queued", steering: true }],
      null,
      0,
    );
    expect(steering).toMatchObject({
      key: "steering",
      queued: 0,
      steering: 1,
    });
  });

  it("falls back to idle with no turns", () => {
    expect(mainAgentState([], null, 0)).toMatchObject({
      key: "idle",
      labelKey: "Idle",
      running: false,
    });
  });
});
