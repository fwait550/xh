import { computed, ref, watch, type ComputedRef } from "vue";
import { type DetailKind } from "../sync";
import { DetailBook } from "../historyDetails";
import { t } from "../i18n";
import {
  arrayOf,
  formatDuration,
  isRunning,
  isToolRunning,
  mergeDetail,
  normalizeDetail,
  previewSearchText,
  statusKey,
  toolKey,
  toolSummary,
  type NormalDetail,
} from "./details";

export interface TimelineDetailsOptions {
  sync: ComputedRef<any>;
  sessionId: ComputedRef<string>;
  turns: ComputedRef<any[]>;
  archiveItems: ComputedRef<Record<string, any>>;
  loadToolArchive: (
    turnId: unknown,
    index: unknown,
    getNeed: (
      id: string,
      step: number,
    ) => { needCall: boolean; needResult: boolean },
  ) => Promise<void>;
}

export function useTimelineDetails(options: TimelineDetailsOptions) {
  const { sync, sessionId, turns, archiveItems, loadToolArchive } = options;

  const historyDetails = ref<any[]>([]);

  const combinedDetails = computed<NormalDetail[]>(() => {
    const result: NormalDetail[] = [];
    const byId = new Map<string, NormalDetail>();
    const push = (detail: NormalDetail) => {
      if (detail.type === "other") return;
      if (detail.rawId) {
        const existing = byId.get(detail.rawId);
        if (existing) {
          mergeDetail(existing, detail);
        } else {
          result.push(detail);
          byId.set(detail.rawId, detail);
        }
        return;
      }
      if (detail.type === "call" || detail.type === "result") {
        const existing = result.find(
          (item) =>
            !item.rawId &&
            item.turn === detail.turn &&
            item.type === detail.type &&
            item.index === detail.index,
        );
        if (existing) {
          mergeDetail(existing, detail);
          return;
        }
      } else if (detail.type === "thinking") {
        const existing = result.find(
          (item) => !item.rawId && item.key === detail.key,
        );
        if (existing) {
          mergeDetail(existing, detail);
          return;
        }
      }
      result.push(detail);
    };
    arrayOf(sync.value?.details).forEach((raw, index) => {
      const fallback = `live:${index}:${raw?.turn ?? ""}:${JSON.stringify(
        raw?.kind ?? "",
      )}:${raw?.at?.offset ?? ""}:${raw?.at?.seq ?? ""}`;
      push(normalizeDetail(raw, fallback));
    });
    arrayOf(historyDetails.value).forEach((raw, index) => {
      push(normalizeDetail(raw, `history:${index}`));
    });
    for (const [id, raw] of Object.entries(archiveItems.value)) {
      push(normalizeDetail(raw, `archive:${id}`));
    }
    return result;
  });

  function detailAgentId(): string | undefined {
    const observing = sync.value?.observing;
    if (!observing) return undefined;
    const agents = arrayOf(sync.value?.agents);
    const info = agents.find((agent: any) => agent?.name === observing);
    for (const field of ["agent_id", "stable_id", "id"]) {
      const value = info?.[field];
      if (typeof value === "string" && value.trim()) return value;
    }
    return String(observing);
  }

  const detailBook = new DetailBook({
    context: () => ({
      session: sessionId.value,
      agent: detailAgentId(),
      revision: Number(sync.value?.detailEpoch ?? 0),
    }),
    onChange: (rows) => {
      historyDetails.value = rows;
    },
  });

  function detailsFor(turnId: unknown): NormalDetail[] {
    const id = String(turnId ?? "");
    return combinedDetails.value.filter((detail) => detail.turn === id);
  }

  function pickStepDetail(
    turnId: unknown,
    type: "call" | "result",
    indexInput: unknown,
  ): NormalDetail | undefined {
    const turn = String(turnId ?? "");
    const index = Number(indexInput ?? 0);
    const matches = combinedDetails.value.filter(
      (detail) =>
        detail.turn === turn && detail.type === type && detail.index === index,
    );
    if (!matches.length) return undefined;
    if (matches.length === 1) return matches[0];
    const combined: NormalDetail = { ...matches[0] };
    for (let i = 1; i < matches.length; i++) mergeDetail(combined, matches[i]);
    return combined;
  }

  function stepCall(turnId: unknown, index: unknown): NormalDetail | undefined {
    return pickStepDetail(turnId, "call", index);
  }

  function stepResult(
    turnId: unknown,
    index: unknown,
  ): NormalDetail | undefined {
    return pickStepDetail(turnId, "result", index);
  }

  function hasCompleteDetailsForTurn(turnId: string): boolean {
    const turn = turns.value.find(
      (item: any) => String(item?.id ?? "") === turnId,
    );
    const steps = arrayOf(turn?.tools);
    if (!steps.length) {
      return combinedDetails.value.some((detail) => detail.turn === turnId);
    }
    return steps.every((step: any) => {
      const index = Number(step?.index ?? 0);
      if (!stepCall(turnId, index)) return false;
      const st = statusKey(step?.status);
      if (st === "done" || st === "failed") {
        return Boolean(stepResult(turnId, index));
      }
      return true;
    });
  }

  function ensureLoadedTurnDetails(): Promise<void> {
    if (!sessionId.value) return Promise.resolve();
    const ids = turns.value
      .map((turn: any) => String(turn?.id ?? ""))
      .filter(Boolean);
    return detailBook.ensureTurns(ids, hasCompleteDetailsForTurn);
  }

  function ensureToolDetails(turnId: string, index: number): Promise<void> {
    if (!turnId) return Promise.resolve();
    const call = stepCall(turnId, index);
    const result = stepResult(turnId, index);
    const needCall = !call || (!call.inputText && !call.preview);
    const needResult =
      !result ||
      (!result.outputText &&
        !result.error &&
        !result.preview &&
        !result.status);
    if (!needCall && !needResult) return Promise.resolve();
    const focus: DetailKind = needCall ? { Call: index } : { Result: index };
    return detailBook.ensureFocus(turnId, focus);
  }

  function ensureThinkingDetails(detail: NormalDetail): Promise<void> {
    const turnId = String(detail?.turn ?? "");
    if (!turnId) return Promise.resolve();
    if (String(detail?.thinking ?? "").trim()) return Promise.resolve();
    return detailBook.ensureFocus(turnId, "Thinking");
  }

  function stepPreview(turnId: unknown, index: unknown): any {
    return (
      stepResult(turnId, index)?.preview ??
      stepCall(turnId, index)?.preview ??
      null
    );
  }

  function stepInput(turnId: unknown, index: unknown): string {
    return stepCall(turnId, index)?.inputText ?? "";
  }

  function stepOutput(turnId: unknown, index: unknown): string {
    const result = stepResult(turnId, index);
    if (!result) return "";
    return result.outputText;
  }

  function stepError(turnId: unknown, index: unknown): string {
    return stepResult(turnId, index)?.error ?? "";
  }

  function stepHasDetails(turnId: unknown, index: unknown): boolean {
    const call = stepCall(turnId, index);
    const result = stepResult(turnId, index);
    return Boolean(
      call?.inputText ||
      result?.outputText ||
      result?.error ||
      result?.preview ||
      call?.preview,
    );
  }

  const nowMs = ref(Date.now());
  let clockTimer: ReturnType<typeof setInterval> | undefined;

  function startClock() {
    if (clockTimer !== undefined) return;
    nowMs.value = Date.now();
    clockTimer = setInterval(() => {
      nowMs.value = Date.now();
    }, 500);
  }

  function stopClock() {
    if (clockTimer === undefined) return;
    clearInterval(clockTimer);
    clockTimer = undefined;
  }

  function stepDuration(turnId: unknown, step: any): string {
    const result = stepResult(turnId, step?.index);
    const call = stepCall(turnId, step?.index);
    let durationMs = result?.durationMs ?? call?.durationMs;
    if (isToolRunning(step)) {
      const started = call?.startedMs ?? result?.startedMs;
      if (started !== undefined) {
        durationMs = Math.max(0, nowMs.value - started);
      }
    }
    return formatDuration(durationMs);
  }

  const hasLiveTool = computed<boolean>(() =>
    turns.value.some((turn) =>
      arrayOf(turn?.tools).some((step: any) => isToolRunning(step)),
    ),
  );

  watch(
    hasLiveTool,
    (live) => {
      if (live) startClock();
      else stopClock();
    },
    { immediate: true },
  );

  function toolsFor(turn: any): any[] {
    return arrayOf(turn?.tools);
  }

  const thinkingByTurn = computed<Map<string, NormalDetail[]>>(() => {
    const map = new Map<string, NormalDetail[]>();
    for (const detail of combinedDetails.value) {
      if (detail.type !== "thinking") continue;
      const key = detail.turn;
      const list = map.get(key) ?? [];
      list.push(detail);
      map.set(key, list);
    }
    return map;
  });

  function thoughtsFor(turnId: unknown): NormalDetail[] {
    return thinkingByTurn.value.get(String(turnId ?? "")) ?? [];
  }

  function thinkingActive(detail: NormalDetail, turn: any): boolean {
    if (!isRunning(turn) || detail.durationMs !== undefined) return false;
    const list = thoughtsFor(turn?.id);
    return list.length > 0 && list[list.length - 1].key === detail.key;
  }

  function activeLabel(turn: any): string {
    const running = toolsFor(turn).filter((step: any) => isToolRunning(step));
    if (running.length === 1) {
      const name = String(running[0]?.name ?? "tool").trim();
      return name ? t("Running {name}", { name }) : t("Running tool");
    }
    if (running.length > 1)
      return t("Running {count} tools", { count: running.length });
    const thoughts = thoughtsFor(turn?.id);
    if (thoughts.some((detail) => detail.durationMs === undefined)) {
      return t("Thinking");
    }
    if (String(turn?.output ?? "").length > 0) return t("Responding");
    return t("Working");
  }

  function haystackFor(turn: any): string {
    const parts: string[] = [
      String(turn?.id ?? ""),
      String(turn?.agent ?? ""),
      String(turn?.prompt ?? ""),
      String(turn?.output ?? ""),
      String(turn?.error ?? ""),
      statusKey(turn?.status),
    ];
    for (const guidance of arrayOf(turn?.guidance)) {
      parts.push(String(guidance?.prompt ?? ""));
    }
    for (const step of toolsFor(turn)) {
      parts.push(
        String(step?.name ?? ""),
        String(step?.status ?? ""),
        toolSummary(stepCall(turn?.id, step?.index)),
      );
    }
    for (const detail of detailsFor(turn?.id)) {
      parts.push(
        detail.thinking,
        detail.inputText,
        detail.outputText,
        detail.error,
        detail.tool,
        detail.status,
        previewSearchText(detail.preview),
      );
    }
    return parts.join("\n").toLowerCase();
  }

  const expandedThinking = ref<Record<string, boolean>>({});
  const expandedTools = ref<Record<string, boolean>>({});
  const toolLoading = ref<Record<string, boolean>>({});

  async function toggleThinking(detail: NormalDetail) {
    const opening = !expandedThinking.value[detail.key];
    expandedThinking.value = {
      ...expandedThinking.value,
      [detail.key]: opening,
    };
    if (opening) await ensureThinkingDetails(detail);
  }

  function isThinkingOpen(detail: NormalDetail): boolean {
    return Boolean(expandedThinking.value[detail.key]);
  }

  function isToolOpen(turnId: unknown, step: any): boolean {
    return Boolean(expandedTools.value[toolKey(turnId, step)]);
  }

  function toolIsLoading(turnId: unknown, step: any): boolean {
    return Boolean(toolLoading.value[toolKey(turnId, step)]);
  }

  async function toggleTool(turn: any, step: any) {
    const key = toolKey(turn?.id, step);
    const opening = !expandedTools.value[key];
    expandedTools.value = { ...expandedTools.value, [key]: opening };
    if (!opening) return;
    toolLoading.value = { ...toolLoading.value, [key]: true };
    try {
      await Promise.all([
        loadToolArchive(turn?.id, step?.index, (id, stepIdx) => {
          const call = stepCall(id, stepIdx);
          const result = stepResult(id, stepIdx);
          return {
            needCall: !call || !call.inputText,
            needResult:
              !result ||
              (!result.outputText &&
                !result.error &&
                !result.preview &&
                !result.status),
          };
        }),
        ensureToolDetails(String(turn?.id ?? ""), Number(step?.index ?? 0)),
      ]);
    } finally {
      toolLoading.value = { ...toolLoading.value, [key]: false };
    }
  }

  function resetDetails() {
    expandedThinking.value = {};
    expandedTools.value = {};
    toolLoading.value = {};
    historyDetails.value = [];
    detailBook.refreshNow();
  }

  function refreshDetailBookIfChanged() {
    detailBook.refreshIfChanged();
  }

  function disposeDetails() {
    stopClock();
  }

  return {
    ensureLoadedTurnDetails,
    detailsFor,
    stepCall,
    stepPreview,
    stepInput,
    stepOutput,
    stepError,
    stepHasDetails,
    stepDuration,
    toolsFor,
    thoughtsFor,
    thinkingActive,
    activeLabel,
    haystackFor,
    toggleThinking,
    isThinkingOpen,
    isToolOpen,
    toolIsLoading,
    toggleTool,
    resetDetails,
    refreshDetailBookIfChanged,
    disposeDetails,
  };
}
