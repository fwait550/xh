import type { AgentInfo } from "../sync";

export type AgentTone = "live" | "warn" | "muted";

export interface AgentStateView {
  key: string;
  labelKey: string;
  tone: AgentTone;
}

type TurnLike = {
  status?: string;
  steering?: boolean;
  prompt?: string;
  agent?: string;
  stats?: { elapsed_ms?: number } | null;
} | null;

export const PHASE_LABEL_KEYS: Record<string, string> = {
  waiting_for_approval: "Awaiting approval",
  calling_model: "Calling model",
  waiting_for_reply: "Waiting for reply",
  running_tool: "Running tool",
  running: "Running",
  queued: "Queued",
  completed: "Completed",
  failed: "Failed",
  cancelled: "Cancelled",
  interrupted: "Interrupted",
  idle: "Idle",
};

const ENDED_STATES: Record<string, AgentStateView> = {
  completed: {
    key: "completed",
    labelKey: PHASE_LABEL_KEYS.completed,
    tone: "muted",
  },
  failed: { key: "failed", labelKey: PHASE_LABEL_KEYS.failed, tone: "warn" },
  cancelled: {
    key: "cancelled",
    labelKey: PHASE_LABEL_KEYS.cancelled,
    tone: "warn",
  },
  interrupted: {
    key: "interrupted",
    labelKey: PHASE_LABEL_KEYS.interrupted,
    tone: "warn",
  },
  idle: { key: "idle", labelKey: PHASE_LABEL_KEYS.idle, tone: "muted" },
};

const LIVE_PHASE_STATES: Record<string, AgentStateView> = {
  waiting_for_approval: {
    key: "waiting_for_approval",
    labelKey: PHASE_LABEL_KEYS.waiting_for_approval,
    tone: "warn",
  },
  calling_model: {
    key: "calling_model",
    labelKey: PHASE_LABEL_KEYS.calling_model,
    tone: "live",
  },
  waiting_for_reply: {
    key: "waiting_for_reply",
    labelKey: PHASE_LABEL_KEYS.waiting_for_reply,
    tone: "live",
  },
  running_tool: {
    key: "running_tool",
    labelKey: PHASE_LABEL_KEYS.running_tool,
    tone: "live",
  },
};

function normalize(value: unknown): string {
  return typeof value === "string" ? value.trim().toLowerCase() : "";
}

function titleCase(value: string): string {
  return value
    .split(/[_\s-]+/)
    .filter(Boolean)
    .map((part) => part.charAt(0).toUpperCase() + part.slice(1))
    .join(" ");
}

function finiteElapsed(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value)
    ? Math.max(0, value)
    : undefined;
}

export function agentPhaseLabelKey(phase?: string | null): string {
  const key = normalize(phase);
  return key ? (PHASE_LABEL_KEYS[key] ?? "") : "";
}

export function isAgentArchived(agent?: AgentInfo | null): boolean {
  return !!agent?.archived_name;
}

export function agentDisplayName(agent: AgentInfo): string {
  return agent.archived_name || agent.name;
}

export function agentDraftKey(agent?: AgentInfo | null): string {
  if (!agent) return "";
  if (agent.agent_id) return agent.agent_id;
  return [agent.name, agent.work_id ?? "", agent.started_at_ms ?? ""].join(
    "\u0000",
  );
}

export function canMessageAgent(agent?: AgentInfo | null): boolean {
  return !!agent && !isAgentArchived(agent);
}

export function agentStateView(agent: AgentInfo): AgentStateView {
  const raw = normalize(agent.state);
  const phase = normalize(agent.progress?.phase);

  if (isAgentArchived(agent)) {
    if (raw && raw !== "idle" && Object.hasOwn(ENDED_STATES, raw)) {
      return ENDED_STATES[raw];
    }
    if (phase && phase !== "idle" && Object.hasOwn(ENDED_STATES, phase)) {
      return ENDED_STATES[phase];
    }
    return { key: "archived", labelKey: "Archived", tone: "muted" };
  }

  if (agent.approval) {
    return { key: "approval", labelKey: "Approval", tone: "warn" };
  }

  if (agent.running) {
    return (
      LIVE_PHASE_STATES[phase] ?? {
        key: "running",
        labelKey: PHASE_LABEL_KEYS.running,
        tone: "live",
      }
    );
  }

  if ((agent.queued ?? 0) > 0) {
    return { key: "queued", labelKey: PHASE_LABEL_KEYS.queued, tone: "warn" };
  }

  if (raw && Object.hasOwn(ENDED_STATES, raw)) return ENDED_STATES[raw];
  if (phase && Object.hasOwn(ENDED_STATES, phase)) return ENDED_STATES[phase];

  if (raw) {
    return { key: raw, labelKey: titleCase(raw), tone: "muted" };
  }
  return ENDED_STATES.idle;
}

export function agentElapsedMs(
  agent: AgentInfo,
  nowMs: number,
): number | undefined {
  if (!isAgentArchived(agent) && agent.running) {
    if (
      typeof agent.started_at_ms === "number" &&
      Number.isFinite(agent.started_at_ms)
    ) {
      return Math.max(0, nowMs - agent.started_at_ms);
    }
    return undefined;
  }
  return finiteElapsed(agent.elapsed_ms);
}

export interface MainStateView extends AgentStateView {
  running: boolean;
  queued: number;
  steering: number;
  elapsedMs?: number;
}

function endedTurn(list: readonly TurnLike[]): TurnLike {
  const ended = list.filter(
    (turn) =>
      turn &&
      typeof turn.status === "string" &&
      turn.status !== "" &&
      turn.status !== "queued" &&
      turn.status !== "running",
  );
  for (let index = ended.length - 1; index >= 0; index--) {
    const turn = ended[index];
    if (turn && (turn.status !== "cancelled" || turn.stats != null)) {
      return turn;
    }
  }
  return ended.at(-1) ?? null;
}

export function mainAgentTurn(
  turns: readonly TurnLike[] | null | undefined,
): TurnLike {
  const list = Array.isArray(turns) ? turns : [];
  const running = list.find((turn) => turn?.status === "running");
  if (running) return running;
  const steering = list.find(
    (turn) => turn?.status === "queued" && !!turn?.steering,
  );
  if (steering) return steering;
  const queued = list.find(
    (turn) => turn?.status === "queued" && !turn?.steering,
  );
  if (queued) return queued;
  return endedTurn(list) ?? list.at(-1) ?? null;
}

export function mainAgentState(
  turns: readonly TurnLike[] | null | undefined,
  startedAtMs: number | null | undefined,
  nowMs: number,
): MainStateView {
  const list = Array.isArray(turns) ? turns : [];
  const running = list.find((turn) => turn?.status === "running");
  const queued = list.filter(
    (turn) => turn?.status === "queued" && !turn?.steering,
  );
  const steering = list.filter(
    (turn) => turn?.status === "queued" && !!turn?.steering,
  );

  if (running) {
    const elapsedMs =
      typeof startedAtMs === "number" && Number.isFinite(startedAtMs)
        ? Math.max(0, nowMs - startedAtMs)
        : undefined;
    return {
      key: "running",
      labelKey: "Working",
      tone: "live",
      running: true,
      queued: queued.length,
      steering: steering.length,
      elapsedMs,
    };
  }

  if (queued.length) {
    return {
      key: "queued",
      labelKey: PHASE_LABEL_KEYS.queued,
      tone: "warn",
      running: false,
      queued: queued.length,
      steering: steering.length,
    };
  }

  if (steering.length) {
    return {
      key: "steering",
      labelKey: "Steering",
      tone: "warn",
      running: false,
      queued: queued.length,
      steering: steering.length,
    };
  }

  const ended = endedTurn(list);
  if (ended) {
    const status = normalize(ended.status);
    const view =
      ENDED_STATES[status] ??
      ({
        key: status,
        labelKey: titleCase(status),
        tone: "muted",
      } satisfies AgentStateView);
    return {
      ...view,
      running: false,
      queued: 0,
      steering: 0,
      elapsedMs: finiteElapsed(ended.stats?.elapsed_ms),
    };
  }

  return {
    ...ENDED_STATES.idle,
    running: false,
    queued: 0,
    steering: 0,
  };
}

function newestAgent(list: readonly AgentInfo[]): AgentInfo | undefined {
  return list.reduce<AgentInfo | undefined>((latest, agent) => {
    if (!latest) return agent;
    const latestStart = finiteElapsed(latest.started_at_ms) ?? -Infinity;
    const agentStart = finiteElapsed(agent.started_at_ms) ?? -Infinity;
    return agentStart >= latestStart ? agent : latest;
  }, undefined);
}

export function resolveSelectedAgent(
  agents: readonly AgentInfo[],
  selected: string,
  previousAgents: readonly AgentInfo[] = [],
): string {
  if (!selected) return "";
  const list = Array.isArray(agents) ? agents : [];
  const id = previousAgents.find((agent) => agent.name === selected)?.agent_id;
  if (id) return list.find((agent) => agent.agent_id === id)?.name ?? "";
  if (list.some((agent) => agent?.name === selected)) return selected;
  const archived = list.filter((agent) => agent?.archived_name === selected);
  if (!archived.length) return "";
  const previousNames = new Set(
    (Array.isArray(previousAgents) ? previousAgents : []).map(
      (agent) => agent?.name,
    ),
  );
  const fresh = archived.filter((agent) => !previousNames.has(agent.name));
  return newestAgent(fresh.length ? fresh : archived)?.name ?? "";
}
