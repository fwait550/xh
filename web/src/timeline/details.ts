import { t } from "../i18n";

export type DetailType = "thinking" | "call" | "result" | "other";

export interface NormalDetail {
  raw: any;
  rawId: string;
  key: string;
  turn: string;
  type: DetailType;
  index: number;
  at: any;
  thinking: string;
  text: string;
  inputValue: any;
  inputText: string;
  outputText: string;
  error: string;
  startedMs?: number;
  durationMs?: number;
  tool: string;
  status: string;
  preview: any;
}

export interface PreviewBlock {
  kind: "diff" | "text";
  path?: string;
  added?: number;
  removed?: number;
  truncated?: boolean;
  hunks?: any[];
  note?: string;
  text?: string;
}

export function arrayOf<T = any>(value: unknown): T[] {
  return Array.isArray(value) ? (value as T[]) : [];
}

export function statusKey(status: unknown): string {
  return String(status ?? "").toLowerCase();
}

export function isQueued(turn: any): boolean {
  return statusKey(turn?.status) === "queued";
}

export function isRunning(turn: any): boolean {
  return statusKey(turn?.status) === "running";
}

export function isToolRunning(step: any): boolean {
  return statusKey(step?.status) === "running";
}

export function isToolFailed(step: any): boolean {
  return statusKey(step?.status) === "failed";
}

export function isToolStopped(step: any): boolean {
  return statusKey(step?.status) === "stopped";
}

export function finiteNumber(value: unknown): number | undefined {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim()) {
    const parsed = Number(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return undefined;
}

export function formatValue(value: any): string {
  if (value == null) return "";
  if (typeof value === "string") {
    const trimmed = value.trim();
    if (
      (trimmed.startsWith("{") && trimmed.endsWith("}")) ||
      (trimmed.startsWith("[") && trimmed.endsWith("]"))
    ) {
      try {
        return JSON.stringify(JSON.parse(trimmed), null, 2);
      } catch {
        return value;
      }
    }
    return value;
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

export function kindIndex(value: any): number | undefined {
  const numeric = finiteNumber(value);
  if (numeric !== undefined) return numeric;
  if (typeof value === "string") {
    const match = value.match(/(\d+)/);
    if (match) return Number(match[1]);
  }
  return undefined;
}

export function parseDetailKind(kind: any): {
  type: DetailType;
  index?: number;
} {
  if (typeof kind === "string") {
    const lower = kind.toLowerCase();
    if (lower.includes("think")) return { type: "thinking" };
    if (lower.includes("call")) {
      return { type: "call", index: kindIndex(kind) ?? 0 };
    }
    if (lower.includes("result")) {
      return { type: "result", index: kindIndex(kind) ?? 0 };
    }
    return { type: "other" };
  }
  if (kind && typeof kind === "object") {
    if (typeof kind.type === "string") return parseDetailKind(kind.type);
    for (const key of Object.keys(kind)) {
      const lower = key.toLowerCase();
      if (lower.includes("think")) return { type: "thinking" };
      if (lower.includes("call")) {
        return {
          type: "call",
          index: kindIndex(kind[key]) ?? kindIndex(key) ?? 0,
        };
      }
      if (lower.includes("result")) {
        return {
          type: "result",
          index: kindIndex(kind[key]) ?? kindIndex(key) ?? 0,
        };
      }
    }
  }
  return { type: "other" };
}

export function normalizeDetail(raw: any, fallbackKey: string): NormalDetail {
  const parsed = parseDetailKind(raw?.kind);
  const rawText = typeof raw?.text === "string" ? raw.text : "";
  const inputValue =
    raw &&
    Object.prototype.hasOwnProperty.call(raw, "input") &&
    raw.input !== undefined
      ? raw.input
      : parsed.type === "call" && rawText
        ? rawText
        : undefined;
  let outputText = "";
  if (parsed.type === "result") {
    if (raw && raw.output !== undefined && raw.output !== null) {
      outputText =
        typeof raw.output === "string" ? raw.output : formatValue(raw.output);
    } else if (!raw?.error) {
      outputText = rawText;
    }
  }
  const rawId = typeof raw?.id === "string" ? raw.id : "";
  const turn = raw?.turn != null ? String(raw.turn) : "";
  const at = raw?.at;
  const index =
    parsed.type === "call" || parsed.type === "result"
      ? (parsed.index ?? finiteNumber(raw?.step) ?? 0)
      : parsed.type === "thinking"
        ? -1
        : (finiteNumber(raw?.step) ?? -1);
  const thinking = parsed.type === "thinking" ? rawText : "";
  let key = fallbackKey;
  if (!rawId && parsed.type === "thinking") {
    key = `${turn}:thinking:${at?.offset ?? ""}:${at?.seq ?? ""}`;
  }
  return {
    raw,
    rawId,
    key: rawId ? `id:${rawId}` : key,
    turn,
    type: parsed.type,
    index,
    at,
    thinking,
    text: rawText,
    inputValue,
    inputText: inputValue !== undefined ? formatValue(inputValue) : "",
    outputText,
    error: typeof raw?.error === "string" ? raw.error : "",
    startedMs: finiteNumber(raw?.started_ms),
    durationMs: finiteNumber(raw?.duration_ms) ?? finiteNumber(raw?.elapsed_ms),
    tool: typeof raw?.tool === "string" ? raw.tool : "",
    status: typeof raw?.status === "string" ? raw.status : "",
    preview: raw?.preview,
  };
}

interface TurnDetails {
  rows: NormalDetail[];
  thoughts: NormalDetail[];
  tools: Map<number, { call?: NormalDetail; result?: NormalDetail }>;
}

// Combine duplicate events from live, history, and archive before indexing
// tool cards. A single tool step may have several distinct event IDs.
export function indexDetails(...sources: readonly unknown[][]) {
  const events = new Map<string, NormalDetail>();
  for (const source of sources) {
    for (const raw of source) {
      const row = normalizeDetail(raw, "");
      if (row.type === "other") continue;
      row.key ||= `${row.type}:${row.index}:${row.turn}`;
      const key =
        !row.rawId && row.type === "thinking" ? `thought:${row.key}` : row.key;
      const existing = events.get(key);
      if (existing) mergeDetail(existing, row);
      else events.set(key, row);
    }
  }
  const turns = new Map<string, TurnDetails>();
  for (const row of events.values()) {
    let turn = turns.get(row.turn);
    if (!turn) {
      turn = { rows: [], thoughts: [], tools: new Map() };
      turns.set(row.turn, turn);
    }
    turn.rows.push(row);
    if (row.type === "thinking") {
      turn.thoughts.push(row);
    } else if (row.type === "call" || row.type === "result") {
      const tool = turn.tools.get(row.index) ?? {};
      const previous = tool[row.type];
      if (previous) {
        const merged = { ...previous };
        mergeDetail(merged, row);
        tool[row.type] = merged;
      } else tool[row.type] = row;
      turn.tools.set(row.index, tool);
    }
  }
  return turns;
}

export function mergeDetail(base: NormalDetail, next: NormalDetail): void {
  if (next.turn && !base.turn) base.turn = next.turn;
  if (next.type !== "other" && base.type === "other") base.type = next.type;
  if (next.index >= 0 && base.index < 0) base.index = next.index;
  if (next.thinking) {
    if (!base.thinking) base.thinking = next.thinking;
    else if (next.thinking.startsWith(base.thinking))
      base.thinking = next.thinking;
    else if (!base.thinking.startsWith(next.thinking)) {
      base.thinking += next.thinking;
    }
  }
  if (
    next.inputText &&
    (!base.inputText || next.inputText.length >= base.inputText.length)
  ) {
    base.inputText = next.inputText;
    base.inputValue = next.inputValue;
  }
  if (
    next.outputText &&
    (!base.outputText || next.outputText.length >= base.outputText.length)
  ) {
    base.outputText = next.outputText;
  }
  if (next.error) base.error = next.error;
  if (next.startedMs !== undefined && base.startedMs === undefined) {
    base.startedMs = next.startedMs;
  }
  if (next.durationMs !== undefined) base.durationMs = next.durationMs;
  if (next.tool) base.tool = next.tool;
  if (next.status) base.status = next.status;
  if (next.preview !== undefined && next.preview !== null) {
    base.preview = next.preview;
  }
  if (!base.at && next.at) base.at = next.at;
}

export function previewObject(preview: any): { kind: string; data: any } {
  if (!preview) return { kind: "", data: null };
  if (typeof preview === "string")
    return { kind: preview.toLowerCase(), data: null };
  if (typeof preview === "object") {
    for (const key of Object.keys(preview)) {
      const lower = key.toLowerCase();
      if (lower.includes("write")) return { kind: "write", data: preview[key] };
      if (lower.includes("batch")) return { kind: "batch", data: preview[key] };
      if (lower.includes("search"))
        return { kind: "search", data: preview[key] };
      if (lower.includes("image")) return { kind: "image", data: preview[key] };
      if (lower.includes("skill")) return { kind: "skill", data: preview[key] };
      if (lower === "background" || lower === "directory") {
        return { kind: lower, data: preview[key] };
      }
    }
  }
  return { kind: "", data: null };
}

export function diffBlock(data: any, fallbackPath = ""): PreviewBlock {
  const diff = data?.diff ?? null;
  const path = typeof data?.path === "string" ? data.path : fallbackPath;
  const added = finiteNumber(diff?.added) ?? finiteNumber(data?.added);
  const removed = finiteNumber(diff?.removed) ?? finiteNumber(data?.removed);
  const truncated = Boolean(diff?.truncated ?? data?.truncated);
  const hunks = arrayOf(diff?.hunks);
  let note = "";
  if (!hunks.length) {
    if (truncated) note = "Diff preview truncated";
    else if (data?.created) note = "New file";
    else note = "No diff hunks";
  }
  return {
    kind: "diff",
    path,
    added,
    removed,
    truncated,
    hunks,
    note,
  };
}

export function previewBlocks(preview: any): PreviewBlock[] {
  const parsed = previewObject(preview);
  if (parsed.kind === "batch") {
    const files = arrayOf(parsed.data?.files);
    const blocks: PreviewBlock[] = [];
    for (const file of files) blocks.push(...previewBlocks(file));
    return blocks;
  }
  if (parsed.kind === "write") {
    return [diffBlock(parsed.data)];
  }
  if (parsed.kind === "search") {
    const search = parsed.data ?? {};
    const files = finiteNumber(search.files) ?? 0;
    const lines = finiteNumber(search.lines) ?? 0;
    const truncated = search.truncated ? ` · ${t("truncated")}` : "";
    return [
      {
        kind: "text",
        text: `${t(files === 1 ? "{count} file" : "{count} files", { count: files })} · ${t(lines === 1 ? "{count} line" : "{count} lines", { count: lines })}${truncated}`,
      },
    ];
  }
  if (parsed.kind === "image") {
    const image = parsed.data ?? {};
    const mime = typeof image.mime === "string" ? image.mime : "image";
    const bytes = finiteNumber(image.bytes);
    return [
      {
        kind: "text",
        text:
          bytes !== undefined
            ? `${mime} · ${t("{count} bytes", { count: bytes })}`
            : mime,
      },
    ];
  }
  if (parsed.kind === "skill") {
    const description =
      typeof parsed.data?.description === "string"
        ? parsed.data.description
        : "";
    if (description) return [{ kind: "text", text: description }];
    return [];
  }
  if (parsed.kind === "background" || parsed.kind === "directory") return [];
  if (parsed.data && Array.isArray(parsed.data.hunks)) {
    return [diffBlock(parsed.data)];
  }
  return [];
}

export function rawInputObject(detail: NormalDetail | undefined): any {
  if (!detail) return null;
  if (detail.inputValue && typeof detail.inputValue === "object") {
    return detail.inputValue;
  }
  if (typeof detail.inputValue === "string") {
    try {
      const parsed = JSON.parse(detail.inputValue);
      if (parsed && typeof parsed === "object") return parsed;
    } catch {
      return null;
    }
  }
  return null;
}

export function toolSummary(call: NormalDetail | undefined): string {
  const obj = rawInputObject(call);
  if (obj) {
    const keys = [
      "command",
      "cmd",
      "path",
      "file",
      "pattern",
      "query",
      "url",
      "target",
      "prompt",
      "description",
      "name",
    ];
    for (const key of keys) {
      const value = obj[key];
      if (typeof value === "string" && value.trim()) {
        if (
          key === "pattern" &&
          typeof obj.path === "string" &&
          obj.path.trim()
        ) {
          return `${value} · ${obj.path}`;
        }
        return value;
      }
    }
    for (const value of Object.values(obj)) {
      if (typeof value === "string" && value.trim()) return value;
    }
  }
  if (call?.inputText) {
    const compact = call.inputText.replace(/\s+/g, " ").trim();
    return compact;
  }
  return "";
}

export function toolKey(turnId: unknown, step: any): string {
  return `${String(turnId ?? "")}:${String(step?.index ?? step?.name ?? "")}`;
}

export function stepKey(step: any, turnId: unknown): string {
  return toolKey(turnId, step);
}

export function formatDuration(msInput: number | undefined): string {
  if (msInput === undefined || !Number.isFinite(msInput)) return "";
  const ms = Math.max(0, msInput);
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const seconds = ms / 1000;
  if (seconds < 60) {
    const rounded =
      seconds < 10 ? seconds.toFixed(1) : Math.round(seconds).toString();
    return `${rounded.replace(/\.0$/, "")}s`;
  }
  const totalSeconds = Math.round(seconds);
  const minutes = Math.floor(totalSeconds / 60);
  const remaining = totalSeconds % 60;
  if (minutes < 60) return `${minutes}m ${String(remaining).padStart(2, "0")}s`;
  const hours = Math.floor(minutes / 60);
  const remMinutes = minutes % 60;
  return `${hours}h ${String(remMinutes).padStart(2, "0")}m`;
}

export function thinkingPreview(detail: NormalDetail, active: boolean): string {
  const lines = String(detail.thinking ?? "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  if (!lines.length) return active ? t("Thinking…") : t("Thought");
  if (active) return lines[lines.length - 1];
  return lines.join(" ");
}

export function turnNote(turn: any): string {
  const status = statusKey(turn?.status);
  if (status === "failed") return turn?.error ? "" : t("Failed");
  if (status === "stopped") return t("Stopped");
  if (
    status === "interrupted" ||
    status === "cancelled" ||
    status === "canceled"
  ) {
    return t("Interrupted");
  }
  return "";
}

export function errorText(error: unknown, fallback: string): string {
  if (error instanceof Error && error.message.trim()) return error.message;
  if (typeof error === "string" && error.trim()) return error;
  return fallback;
}

export function previewSearchText(preview: any): string {
  if (!preview) return "";
  try {
    return JSON.stringify(preview);
  } catch {
    return "";
  }
}

export function diffLineKind(line: any): string {
  const kind = typeof line?.kind === "string" ? line.kind.toLowerCase() : "";
  if (kind.includes("add")) return "added";
  if (kind.includes("remov") || kind.includes("del")) return "removed";
  if (kind.includes("context")) return "context";
  if (typeof line?.text === "string") return "context";
  return "context";
}

export function diffLineText(line: any): string {
  if (typeof line?.text === "string") return line.text;
  if (typeof line?.content === "string") return line.content;
  return "";
}

export function diffLineSign(line: any): string {
  const kind = diffLineKind(line);
  if (kind === "added") return "+";
  if (kind === "removed") return "-";
  return " ";
}

export function hunkLabel(hunk: any): string {
  const oldStart = hunk?.old_start ?? hunk?.oldStart ?? 0;
  const newStart = hunk?.new_start ?? hunk?.newStart ?? 0;
  const oldCount = hunk?.old_count ?? hunk?.oldCount ?? "";
  const newCount = hunk?.new_count ?? hunk?.newCount ?? "";
  return `@@ -${oldStart}${oldCount !== "" ? `,${oldCount}` : ""} +${newStart}${
    newCount !== "" ? `,${newCount}` : ""
  } @@`;
}

export function imageEntryIndex(entry: any): number {
  const raw = entry?.index ?? entry?.ordinal ?? 0;
  const n = Number(raw);
  return Number.isFinite(n) ? n : 0;
}

export function itemImage(item: any): { mime: string; data: string } | null {
  if (!item || typeof item !== "object") return null;
  const candidate =
    item.mime && item.data
      ? item
      : item.image && item.image.mime && item.image.data
        ? item.image
        : null;
  if (!candidate) return null;
  if (
    typeof candidate.mime !== "string" ||
    typeof candidate.data !== "string"
  ) {
    return null;
  }
  return { mime: candidate.mime, data: candidate.data };
}

export function imageNumber(entry: any): number {
  return imageEntryIndex(entry) + 1;
}

export function replyImages(reply: any): any[] {
  const candidates = [reply, reply?.withdrawn, reply?.Withdrawn];
  for (const body of candidates) {
    if (!body || typeof body !== "object") continue;
    const images = arrayOf(body.images);
    const valid = images.filter(
      (image: any) =>
        image &&
        typeof image.mime === "string" &&
        image.mime.trim() &&
        typeof image.data === "string" &&
        image.data.trim(),
    );
    if (valid.length) return valid;
  }
  return [];
}

export function newOperation(): string {
  const source = globalThis.crypto as Crypto | undefined;
  if (source && typeof source.randomUUID === "function") {
    return source.randomUUID().replace(/-/g, "");
  }
  return `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 12)}`;
}
