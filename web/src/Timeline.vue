<script setup lang="ts">
import {
  computed,
  nextTick,
  onBeforeUnmount,
  onMounted,
  reactive,
  ref,
  watch,
} from "vue";
import MarkdownIt from "markdown-it";
import XInput from "./components/XInput.vue";
import { toast } from "vue-sonner";
import {
  AlertTriangle,
  ArrowDown,
  Brain,
  ChevronDown,
  ChevronRight,
  Clock,
  FileDiff,
  FilePen,
  FileText,
  History,
  Image as ImageIcon,
  LoaderCircle,
  MessageSquare,
  Search,
  Sparkles,
  Terminal,
  Undo2,
  Wrench,
  X,
} from "lucide-vue-next";
import { rpc, type DetailKind } from "./sync";
import { DetailBook } from "./historyDetails";
import { t, label as translate } from "./i18n";

const props = defineProps<{
  sync: any;
  view: boolean;
}>();

const emit = defineEmits<{
  (e: "draft", text: string, images?: any[]): void;
}>();

type DetailType = "thinking" | "call" | "result" | "other";

interface NormalDetail {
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

const md = new MarkdownIt({
  html: false,
  linkify: true,
  breaks: true,
  typographer: false,
});

function escapeHtml(value: string): string {
  return value
    .replace(/&/g, "&amp;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;")
    .replace(/"/g, "&quot;")
    .replace(/'/g, "&#39;");
}

md.validateLink = (url: string): boolean => {
  const trimmed = String(url ?? "")
    .trim()
    .toLowerCase();
  if (!trimmed) return false;
  if (trimmed.startsWith("//")) return false;
  if (/^(javascript|vbscript|file|blob):/.test(trimmed)) return false;
  if (/^data:/.test(trimmed)) return false;
  if (/^[a-z][a-z0-9+.-]*:/.test(trimmed)) {
    return /^(https?|mailto|tel):/.test(trimmed);
  }
  return true;
};

md.renderer.rules.link_open = (tokens, idx, options, _env, self) => {
  const token = tokens[idx];
  token.attrSet("target", "_blank");
  token.attrSet("rel", "noopener noreferrer nofollow");
  return self.renderToken(tokens, idx, options);
};

md.renderer.rules.image = (tokens, idx) => {
  const token = tokens[idx];
  const alt = token.content ?? "";
  const label = alt.trim()
    ? `${t("Image blocked")}: ${alt.trim()}`
    : t("Image blocked");
  return `<span class="blocked-image" role="img" aria-label="${escapeHtml(
    label,
  )}">${escapeHtml(label)}</span>`;
};

const markdownCache = new Map<string, string>();
const promptCache = new Map<string, string>();

function remember(
  cache: Map<string, string>,
  key: string,
  value: string,
): string {
  if (cache.size > 240) cache.clear();
  cache.set(key, value);
  return value;
}

function renderMarkdown(value: unknown): string {
  const source = typeof value === "string" ? value : String(value ?? "");
  if (source.length <= 20000) {
    const cached = markdownCache.get(source);
    if (cached !== undefined) return cached;
  }
  const html = md.render(source);
  if (source.length <= 20000) remember(markdownCache, source, html);
  return html;
}

function renderPrompt(turn: any): string {
  const source = typeof turn?.prompt === "string" ? turn.prompt : "";
  if (source.length <= 20000) {
    const cached = promptCache.get(source);
    if (cached !== undefined) return cached;
  }
  const numbers: number[] = [];
  const tokenized = source.replace(
    /\[Image #(\d+)\]/g,
    (_match: string, digits: string) => {
      numbers.push(Number(digits));
      return `@@XHIMAGE${numbers.length - 1}@@`;
    },
  );
  let html = md.render(tokenized);
  html = html.replace(/@@XHIMAGE(\d+)@@/g, (_match, index) => {
    const n = numbers[Number(index)];
    const label = Number.isFinite(n) ? `${t("Image")} #${n}` : t("Image");
    return `<span class="image-chip">${escapeHtml(label)}</span>`;
  });
  if (source.length <= 20000) remember(promptCache, source, html);
  return html;
}

function statusKey(status: unknown): string {
  return String(status ?? "").toLowerCase();
}

function isQueued(turn: any): boolean {
  return statusKey(turn?.status) === "queued";
}

function isRunning(turn: any): boolean {
  return statusKey(turn?.status) === "running";
}

function isToolRunning(step: any): boolean {
  return statusKey(step?.status) === "running";
}

function isToolFailed(step: any): boolean {
  return statusKey(step?.status) === "failed";
}

function isToolStopped(step: any): boolean {
  return statusKey(step?.status) === "stopped";
}

function finiteNumber(value: unknown): number | undefined {
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string" && value.trim()) {
    const parsed = Number(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return undefined;
}

function formatValue(value: any): string {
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

function kindIndex(value: any): number | undefined {
  const numeric = finiteNumber(value);
  if (numeric !== undefined) return numeric;
  if (typeof value === "string") {
    const match = value.match(/(\d+)/);
    if (match) return Number(match[1]);
  }
  return undefined;
}

function parseDetailKind(kind: any): { type: DetailType; index?: number } {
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

function normalizeDetail(raw: any, fallbackKey: string): NormalDetail {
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

function mergeDetail(base: NormalDetail, next: NormalDetail): void {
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

const sessionId = computed<string>(() => {
  const snapshot = props.sync?.snapshot;
  if (snapshot && snapshot.id != null) return String(snapshot.id);
  if (props.sync?.current != null) return String(props.sync.current);
  return "";
});

const ready = computed<any>(() => props.sync?.ready ?? null);

const turns = computed<any[]>(() =>
  Array.isArray(props.sync?.snapshot?.turns) ? props.sync.snapshot.turns : [],
);

const query = ref("");
const searchActive = computed<boolean>(() => query.value.trim().length > 0);

interface ArchiveState {
  session: string;
  loaded: boolean;
  loading: boolean;
  enabled: boolean;
  images: any[];
  details: any[];
  items: Record<string, any>;
  missing: Record<string, boolean>;
  loadingItems: Record<string, boolean>;
}

const historyDetails = ref<any[]>([]);
const archive = reactive<ArchiveState>({
  session: "",
  loaded: false,
  loading: false,
  enabled: false,
  images: [],
  details: [],
  items: {},
  missing: {},
  loadingItems: {},
});

let archiveSeq = 0;
const pendingItems = new Map<string, Promise<any | null>>();

function arrayOf<T = any>(value: unknown): T[] {
  return Array.isArray(value) ? (value as T[]) : [];
}

function ensureArchiveForSession() {
  const sid = sessionId.value;
  if (!sid) return;
  if (archive.session === sid && archive.loaded) return;
  void loadArchive();
}

async function loadArchive(force = false): Promise<void> {
  if (props.sync?.observing) return;
  const sid = sessionId.value;
  if (!sid) return;
  if (archive.loading) return;
  if (!force && archive.session === sid && archive.loaded) return;
  const seq = ++archiveSeq;
  archive.loading = true;
  archive.session = sid;
  try {
    const response = await fetch(
      `/api/v1/archive?session=${encodeURIComponent(sid)}`,
      { credentials: "same-origin" },
    );
    if (!response.ok) throw new Error(`HTTP ${response.status}`);
    const body = await response.json();
    if (seq !== archiveSeq || sessionId.value !== sid) return;
    archive.loaded = true;
    archive.enabled = body?.enabled !== false;
    archive.images = archive.enabled ? arrayOf(body?.images) : [];
    archive.details = archive.enabled ? arrayOf(body?.details) : [];
    ensureImagesForTurns();
  } catch {
    if (seq !== archiveSeq || sessionId.value !== sid) return;
    archive.loaded = true;
    archive.enabled = false;
    archive.images = [];
    archive.details = [];
  } finally {
    if (seq === archiveSeq) archive.loading = false;
  }
}

function fetchArchiveItem(idInput: unknown): Promise<any | null> {
  const sid = sessionId.value;
  const id = typeof idInput === "string" ? idInput : String(idInput ?? "");
  if (!sid || !id || !archive.enabled) return Promise.resolve(null);
  if (archive.items[id] !== undefined)
    return Promise.resolve(archive.items[id]);
  if (archive.missing[id]) return Promise.resolve(null);
  const pendingKey = `${sid}|${id}`;
  const existing = pendingItems.get(pendingKey);
  if (existing) return existing;
  const promise = (async () => {
    archive.loadingItems[id] = true;
    try {
      const response = await fetch(
        `/api/v1/archive?session=${encodeURIComponent(
          sid,
        )}&id=${encodeURIComponent(id)}`,
        { credentials: "same-origin" },
      );
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const body = await response.json();
      if (sessionId.value !== sid) return null;
      if (body === null || body === undefined)
        throw new Error("empty archive item");
      archive.items[id] = body;
      return body;
    } catch {
      if (sessionId.value === sid) archive.missing[id] = true;
      return null;
    } finally {
      if (sessionId.value === sid) delete archive.loadingItems[id];
      pendingItems.delete(pendingKey);
    }
  })();
  pendingItems.set(pendingKey, promise);
  return promise;
}

function imageEntryIndex(entry: any): number {
  const raw = entry?.index ?? entry?.ordinal ?? 0;
  const n = Number(raw);
  return Number.isFinite(n) ? n : 0;
}

function itemImage(item: any): { mime: string; data: string } | null {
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

const imageUrlCache = new Map<string, string>();

function imageSrc(entry: any): string {
  if (!entry || entry.id == null) return "";
  const id = String(entry.id);
  const cached = imageUrlCache.get(id);
  if (cached !== undefined) return cached;
  const image = itemImage(archive.items[entry.id]);
  if (!image) return "";
  const mime = image.mime.trim().toLowerCase();
  if (!/^image\/(png|jpe?g|gif|webp|avif|bmp)$/.test(mime)) return "";
  if (!/^[A-Za-z0-9+/=\s]+$/.test(image.data)) return "";
  const data = image.data.replace(/\s+/g, "");
  if (!data) return "";
  const src = `data:${mime};base64,${data}`;
  imageUrlCache.set(id, src);
  return src;
}

const imagesByTurn = computed<Map<string, any[]>>(() => {
  const map = new Map<string, any[]>();
  for (const entry of archive.images) {
    if (!entry || entry.id == null || entry.turn == null) continue;
    const turnId = String(entry.turn);
    const list = map.get(turnId) ?? [];
    list.push(entry);
    map.set(turnId, list);
  }
  for (const list of map.values()) {
    list.sort((a, b) => imageEntryIndex(a) - imageEntryIndex(b));
  }
  return map;
});

function imagesFor(turnId: unknown): any[] {
  return imagesByTurn.value.get(String(turnId ?? "")) ?? [];
}

function imageNumber(entry: any): number {
  return imageEntryIndex(entry) + 1;
}

function ensureImagesForTurns() {
  if (!archive.enabled) return;
  const loaded = new Set(turns.value.map((turn) => String(turn?.id ?? "")));
  for (const entry of archive.images) {
    if (!entry || entry.id == null) continue;
    if (entry.turn == null || !loaded.has(String(entry.turn))) continue;
    if (archive.items[entry.id] !== undefined || archive.missing[entry.id]) {
      continue;
    }
    void fetchArchiveItem(entry.id);
  }
}

function ensureImagesForTurn(turnId: unknown): Promise<void> {
  if (!archive.enabled) return Promise.resolve();
  const list = imagesFor(turnId);
  return Promise.all(list.map((entry) => fetchArchiveItem(entry.id))).then(
    () => undefined,
  );
}

function resolvedImagesForTurn(turnId: unknown): any[] {
  const result: any[] = [];
  for (const entry of imagesFor(turnId)) {
    const image = itemImage(archive.items[entry?.id]);
    if (image) result.push(image);
  }
  return result;
}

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
  arrayOf(props.sync?.details).forEach((raw, index) => {
    const fallback = `live:${index}:${raw?.turn ?? ""}:${JSON.stringify(
      raw?.kind ?? "",
    )}:${raw?.at?.offset ?? ""}:${raw?.at?.seq ?? ""}`;
    push(normalizeDetail(raw, fallback));
  });
  arrayOf(historyDetails.value).forEach((raw, index) => {
    push(normalizeDetail(raw, `history:${index}`));
  });
  for (const [id, raw] of Object.entries(archive.items)) {
    push(normalizeDetail(raw, `archive:${id}`));
  }
  return result;
});

function detailAgentId(): string | undefined {
  const observing = props.sync?.observing;
  if (!observing) return undefined;
  const agents = arrayOf(props.sync?.agents);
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
    revision: Number(props.sync?.detailEpoch ?? 0),
  }),
  onChange: (rows) => {
    historyDetails.value = rows;
  },
});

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

function stepResult(turnId: unknown, index: unknown): NormalDetail | undefined {
  return pickStepDetail(turnId, "result", index);
}

function ensureToolDetails(turnId: string, index: number): Promise<void> {
  if (!turnId) return Promise.resolve();
  const call = stepCall(turnId, index);
  const result = stepResult(turnId, index);
  const needCall = !call || (!call.inputText && !call.preview);
  const needResult =
    !result ||
    (!result.outputText && !result.error && !result.preview && !result.status);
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

function previewObject(preview: any): { kind: string; data: any } {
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

interface PreviewBlock {
  kind: "diff" | "text";
  path?: string;
  added?: number;
  removed?: number;
  truncated?: boolean;
  hunks?: any[];
  note?: string;
  text?: string;
}

function diffBlock(data: any, fallbackPath = ""): PreviewBlock {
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

function previewBlocks(preview: any): PreviewBlock[] {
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

function rawInputObject(detail: NormalDetail | undefined): any {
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

function toolSummary(call: NormalDetail | undefined): string {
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

const toolIconMap: Record<string, any> = {
  file: FileText,
  edit: FilePen,
  terminal: Terminal,
  search: Search,
};

function toolIcon(name: unknown): any {
  const lower = String(name ?? "").toLowerCase();
  if (/shell|bash|exec|terminal|command|run/.test(lower))
    return toolIconMap.terminal;
  if (/edit|write|patch|replace|apply/.test(lower)) return toolIconMap.edit;
  if (/read|file|view|open|cat/.test(lower)) return toolIconMap.file;
  if (/grep|search|find|glob|list|query/.test(lower)) return toolIconMap.search;
  return Wrench;
}

function toolKey(turnId: unknown, step: any): string {
  return `${String(turnId ?? "")}:${String(step?.index ?? step?.name ?? "")}`;
}

function stepKey(step: any, turnId: unknown): string {
  return toolKey(turnId, step);
}

function formatDuration(msInput: number | undefined): string {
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

function thinkingPreview(detail: NormalDetail, active: boolean): string {
  const lines = String(detail.thinking ?? "")
    .split(/\r?\n/)
    .map((line) => line.trim())
    .filter(Boolean);
  if (!lines.length) return active ? t("Thinking…") : t("Thought");
  if (active) return lines[lines.length - 1];
  return lines.join(" ");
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

function turnNote(turn: any): string {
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

function errorText(error: unknown, fallback: string): string {
  if (error instanceof Error && error.message.trim()) return error.message;
  if (typeof error === "string" && error.trim()) return error;
  return fallback;
}

function previewSearchText(preview: any): string {
  if (!preview) return "";
  try {
    return JSON.stringify(preview);
  } catch {
    return "";
  }
}

function haystackFor(turn: any): string {
  const parts: string[] = [
    String(turn?.id ?? ""),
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

const visibleTurns = computed<any[]>(() => {
  const needle = query.value.trim().toLowerCase();
  if (!needle) return turns.value;
  return turns.value.filter((turn) => haystackFor(turn).includes(needle));
});

const toolCallEntries = computed<Map<string, any>>(() => {
  const map = new Map<string, any>();
  for (const entry of archive.details) {
    if (!entry || entry.id == null) continue;
    const parsed = parseDetailKind(entry.kind);
    if (parsed.type !== "call" && parsed.type !== "result") continue;
    const stepIndex =
      finiteNumber(entry.step) ??
      finiteNumber(entry.index) ??
      parsed.index ??
      0;
    const key = `${String(entry.turn ?? "")}:${parsed.type}:${stepIndex}`;
    map.set(key, entry);
  }
  return map;
});

async function loadToolArchive(turnId: unknown, index: unknown): Promise<void> {
  if (!archive.loaded) await loadArchive();
  if (!archive.enabled) return;
  const id = String(turnId ?? "");
  const step = Number(index ?? 0);
  const requests: Promise<any>[] = [];
  const call = stepCall(id, step);
  const result = stepResult(id, step);
  const needCall = !call || !call.inputText;
  const needResult =
    !result ||
    (!result.outputText && !result.error && !result.preview && !result.status);
  if (needCall) {
    const entry = toolCallEntries.value.get(`${id}:call:${step}`);
    if (entry?.id != null && archive.items[entry.id] === undefined) {
      requests.push(fetchArchiveItem(entry.id));
    }
  }
  if (needResult) {
    const entry = toolCallEntries.value.get(`${id}:result:${step}`);
    if (entry?.id != null && archive.items[entry.id] === undefined) {
      requests.push(fetchArchiveItem(entry.id));
    }
  }
  if (requests.length) await Promise.all(requests);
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
      loadToolArchive(turn?.id, step?.index),
      ensureToolDetails(String(turn?.id ?? ""), Number(step?.index ?? 0)),
    ]);
  } finally {
    toolLoading.value = { ...toolLoading.value, [key]: false };
  }
}

function diffLineKind(line: any): string {
  const kind = typeof line?.kind === "string" ? line.kind.toLowerCase() : "";
  if (kind.includes("add")) return "added";
  if (kind.includes("remov") || kind.includes("del")) return "removed";
  if (kind.includes("context")) return "context";
  if (typeof line?.text === "string") return "context";
  return "context";
}

function diffLineText(line: any): string {
  if (typeof line?.text === "string") return line.text;
  if (typeof line?.content === "string") return line.content;
  return "";
}

function diffLineSign(line: any): string {
  const kind = diffLineKind(line);
  if (kind === "added") return "+";
  if (kind === "removed") return "-";
  return " ";
}

function hunkLabel(hunk: any): string {
  const oldStart = hunk?.old_start ?? hunk?.oldStart ?? 0;
  const newStart = hunk?.new_start ?? hunk?.newStart ?? 0;
  const oldCount = hunk?.old_count ?? hunk?.oldCount ?? "";
  const newCount = hunk?.new_count ?? hunk?.newCount ?? "";
  return `@@ -${oldStart}${oldCount !== "" ? `,${oldCount}` : ""} +${newStart}${
    newCount !== "" ? `,${newCount}` : ""
  } @@`;
}

const withdrawBusy = ref<string | null>(null);

function newOperation(): string {
  const source = globalThis.crypto as Crypto | undefined;
  if (source && typeof source.randomUUID === "function") {
    return source.randomUUID().replace(/-/g, "");
  }
  return `${Date.now().toString(36)}${Math.random().toString(36).slice(2, 12)}`;
}

function replyImages(reply: any): any[] {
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

async function withdrawQueued(turn: any) {
  if (props.view || withdrawBusy.value) return;
  const id = String(turn?.id ?? "");
  if (!id) return;
  withdrawBusy.value = id;
  const prompt = String(turn?.prompt ?? "");
  try {
    const reply = await rpc<any>({
      op: "withdraw",
      session: sessionId.value,
      id,
      operation: newOperation(),
    });
    let images = replyImages(reply);
    if (!images.length) {
      await ensureImagesForTurn(id);
      images = resolvedImagesForTurn(id);
    }
    emit("draft", prompt, images.length ? images : undefined);
  } catch (error) {
    toast.error(
      `${t("Could not withdraw message")}: ${errorText(error, t("the request failed"))}`,
    );
  } finally {
    withdrawBusy.value = null;
  }
}

const olderBusy = ref(false);
let suppressNew = false;
const olderLoading = computed<boolean>(
  () => olderBusy.value || props.sync?.loadingOlder === true,
);
const canLoadOlder = computed<boolean>(() => {
  if (typeof props.sync?.older !== "function") return false;
  if (props.sync?.hasOlder === false) return false;
  if (props.sync?.hasOlder === true) return true;
  return turns.value.length > 0;
});

async function loadOlder() {
  if (olderLoading.value) return;
  const scroller = scrollerEl.value;
  const previousHeight = scroller?.scrollHeight ?? 0;
  const previousTop = scroller?.scrollTop ?? 0;
  const wasAtBottom = atBottom.value;
  olderBusy.value = true;
  suppressNew = true;
  try {
    await props.sync.older();
    await nextTick();
    if (sessionId.value) {
      void ensureLoadedTurnDetails();
    }
    if (scroller && !wasAtBottom && !atBottom.value && previousHeight) {
      scroller.scrollTop =
        previousTop + (scroller.scrollHeight - previousHeight);
    }
    if (sessionId.value) {
      void loadArchive(true);
    }
  } catch (error) {
    toast.error(
      `${t("Could not load older messages")}: ${errorText(error, t("the request failed"))}`,
    );
  } finally {
    suppressNew = false;
    olderBusy.value = false;
  }
}

const scrollerEl = ref<HTMLElement | null>(null);
const atBottom = ref(true);
const hasNew = ref(false);

function isNearBottom(el: HTMLElement): boolean {
  return el.scrollHeight - el.scrollTop - el.clientHeight < 56;
}

function onScroll() {
  const el = scrollerEl.value;
  if (!el) return;
  const near = isNearBottom(el);
  atBottom.value = near;
  if (near) hasNew.value = false;
}

function jumpToBottom() {
  const el = scrollerEl.value;
  if (!el) return;
  el.scrollTop = el.scrollHeight;
  atBottom.value = true;
  hasNew.value = false;
}

function clearSearch() {
  query.value = "";
}

const contentKey = computed<string>(() => {
  const sid = sessionId.value;
  const list = visibleTurns.value;
  return (
    sid +
    "|" +
    list
      .map((turn) => {
        const details = detailsFor(turn?.id)
          .map(
            (detail) =>
              `${detail.type}:${detail.key}:${detail.thinking.length}:${
                detail.outputText.length
              }:${detail.inputText.length}:${detail.durationMs ?? ""}:${
                detail.status
              }:${detail.error.length}`,
          )
          .join(",");
        const tools = toolsFor(turn)
          .map((step: any) => `${step?.index}:${step?.name}:${step?.status}`)
          .join(",");
        const guidance = arrayOf(turn?.guidance)
          .map((item: any) => `${item?.id ?? ""}:${item?.prompt?.length ?? 0}`)
          .join(",");
        return [
          turn?.id,
          statusKey(turn?.status),
          String(turn?.prompt ?? "").length,
          String(turn?.output ?? "").length,
          String(turn?.error ?? "").length,
          tools,
          guidance,
          details,
        ].join("~");
      })
      .join("|")
  );
});

watch(
  contentKey,
  async (key, previous) => {
    await nextTick();
    const el = scrollerEl.value;
    if (!el) return;
    if (searchActive.value) return;
    if (!previous || atBottom.value) {
      el.scrollTop = el.scrollHeight;
      hasNew.value = false;
    } else if (key !== previous && !suppressNew) {
      hasNew.value = true;
    }
  },
  { flush: "post" },
);

watch(query, async () => {
  await nextTick();
  const el = scrollerEl.value;
  if (!el) return;
  if (searchActive.value) {
    el.scrollTop = 0;
    hasNew.value = false;
  } else {
    atBottom.value = true;
    el.scrollTop = el.scrollHeight;
    hasNew.value = false;
  }
});

watch(
  sessionId,
  async (sid) => {
    archiveSeq++;
    pendingItems.clear();
    archive.session = "";
    archive.loaded = false;
    archive.loading = false;
    archive.enabled = false;
    archive.images = [];
    archive.details = [];
    archive.items = {};
    archive.missing = {};
    archive.loadingItems = {};
    imageUrlCache.clear();
    query.value = "";
    expandedThinking.value = {};
    expandedTools.value = {};
    toolLoading.value = {};
    historyDetails.value = [];
    detailBook.refreshNow();
    withdrawBusy.value = null;
    olderBusy.value = false;
    atBottom.value = true;
    hasNew.value = false;
    if (sid) void loadArchive();
    await nextTick();
    const el = scrollerEl.value;
    if (el) el.scrollTop = el.scrollHeight;
  },
  { immediate: true },
);

watch(
  () => turns.value.map((turn: any) => String(turn?.id ?? "")).join("|"),
  async (key, previous) => {
    if (!sessionId.value) return;
    void ensureLoadedTurnDetails();
    if (!archive.loaded && !archive.loading) {
      await loadArchive();
    } else if (previous !== undefined && !archive.loading) {
      await loadArchive(true);
    }
    ensureImagesForTurns();
    if (key !== previous) await nextTick();
  },
  { immediate: true },
);

watch(
  () => archive.images,
  () => ensureImagesForTurns(),
  { immediate: true },
);

watch(
  [
    sessionId,
    () => props.sync?.observing ?? "",
    () => Number(props.sync?.detailEpoch ?? 0),
  ],
  async () => {
    detailBook.refreshIfChanged();
    if (!sessionId.value) {
      return;
    }
    await nextTick();
    await ensureLoadedTurnDetails();
  },
  { immediate: true },
);

const lightbox = ref<{ src: string; alt: string } | null>(null);

function openLightbox(entry: any) {
  const src = imageSrc(entry);
  if (!src) return;
  const number = imageNumber(entry);
  lightbox.value = { src, alt: `${t("Attached image")} ${number}` };
}

function closeLightbox() {
  lightbox.value = null;
}

function onKeydown(event: KeyboardEvent) {
  if (event.key === "Escape" && lightbox.value) {
    event.preventDefault();
    closeLightbox();
  }
}

onMounted(() => {
  window.addEventListener("keydown", onKeydown);
  if (sessionId.value) void loadArchive();
  else ensureArchiveForSession();
  const el = scrollerEl.value;
  if (el) el.scrollTop = el.scrollHeight;
});

onBeforeUnmount(() => {
  window.removeEventListener("keydown", onKeydown);
  stopClock();
  archiveSeq++;
  pendingItems.clear();
});
</script>

<template>
  <section
    class="timeline"
    :class="{ 'is-view': view }"
    :aria-label="t('Transcript')"
  >
    <header class="bar">
      <div class="bar-inner">
        <div class="search-box">
          <Search class="search-icon" :size="14" aria-hidden="true" />
          <XInput
            v-model="query"
            class="search-input"
            type="search"
            :placeholder="t('Search loaded history')"
            :aria-label="t('Search loaded history')"
            autocomplete="off"
            spellcheck="false"
          />
          <button
            v-if="query"
            class="clear-search"
            type="button"
            :aria-label="t('Clear search')"
            :title="t('Clear search')"
            @click="clearSearch"
          >
            <X :size="13" aria-hidden="true" />
          </button>
        </div>
        <span v-if="searchActive" class="match-count" aria-live="polite">
          {{ visibleTurns.length }} / {{ turns.length }}
        </span>
        <button
          v-if="canLoadOlder"
          class="older-btn"
          type="button"
          :disabled="olderLoading"
          :title="t('Load older messages')"
          @click="loadOlder"
        >
          <LoaderCircle
            v-if="olderLoading"
            class="spin"
            :size="14"
            aria-hidden="true"
          />
          <History v-else :size="14" aria-hidden="true" />
          <span>{{ olderLoading ? t("Loading") : t("Older") }}</span>
        </button>
      </div>
    </header>

    <div class="main">
      <div
        ref="scrollerEl"
        class="scroller"
        role="log"
        aria-live="polite"
        @scroll.passive="onScroll"
      >
        <div class="stack">
          <div v-if="!visibleTurns.length" class="empty">
            <template v-if="searchActive">
              <Search :size="22" aria-hidden="true" />
              <p>
                {{
                  t("No loaded messages match “{query}”", {
                    query: query.trim(),
                  })
                }}
              </p>
              <button type="button" class="empty-btn" @click="clearSearch">
                {{ t("Clear search") }}
              </button>
            </template>
            <template v-else-if="!props.sync?.snapshot">
              <LoaderCircle
                v-if="!ready"
                class="spin"
                :size="22"
                aria-hidden="true"
              />
              <MessageSquare v-else :size="22" aria-hidden="true" />
              <p>
                {{ ready ? t("No messages yet") : t("Connecting to session…") }}
              </p>
            </template>
            <template v-else>
              <MessageSquare :size="22" aria-hidden="true" />
              <p>{{ t("No messages yet") }}</p>
              <span>{{
                t("Send a prompt from the composer to start the transcript.")
              }}</span>
            </template>
          </div>

          <ol v-else class="turns">
            <li
              v-for="turn in visibleTurns"
              :key="turn.id"
              class="turn"
              :class="statusKey(turn.status)"
            >
              <template v-if="isQueued(turn)">
                <div
                  class="user-bubble"
                  :class="turn.steering ? 'is-steering' : 'is-queued'"
                >
                  <div
                    v-if="turn.prompt"
                    class="markdown user-markdown"
                    v-html="renderPrompt(turn)"
                  ></div>
                  <div v-if="imagesFor(turn.id).length" class="attachments">
                    <template
                      v-for="img in imagesFor(turn.id)"
                      :key="img.id ?? imageEntryIndex(img)"
                    >
                      <button
                        v-if="imageSrc(img)"
                        class="thumb"
                        type="button"
                        :title="`${t('Attached image')} #${imageNumber(img)}`"
                        @click="openLightbox(img)"
                      >
                        <img
                          :src="imageSrc(img)"
                          :alt="`${t('Attached image')} ${imageNumber(img)}`"
                          loading="lazy"
                        />
                      </button>
                      <div
                        v-else
                        class="thumb thumb-state"
                        :class="{ missing: archive.missing[img.id] }"
                      >
                        <LoaderCircle
                          v-if="archive.loadingItems[img.id]"
                          class="spin"
                          :size="16"
                          aria-hidden="true"
                        />
                        <template v-else>
                          <ImageIcon :size="15" aria-hidden="true" />
                          <span>{{ t("Unavailable") }}</span>
                        </template>
                      </div>
                    </template>
                  </div>
                  <div class="queued-foot">
                    <span class="queued-label">
                      <Clock :size="12" aria-hidden="true" />
                      {{ t(turn.steering ? "Steering" : "Queued") }}
                    </span>
                    <button
                      v-if="!view"
                      class="withdraw-btn"
                      type="button"
                      :disabled="withdrawBusy === turn.id"
                      :title="t('Withdraw and restore as draft')"
                      @click="withdrawQueued(turn)"
                    >
                      <LoaderCircle
                        v-if="withdrawBusy === turn.id"
                        class="spin"
                        :size="12"
                        aria-hidden="true"
                      />
                      <Undo2 v-else :size="12" aria-hidden="true" />
                      <span>{{ t("Withdraw") }}</span>
                    </button>
                  </div>
                </div>
              </template>

              <template v-else>
                <div class="user-bubble">
                  <div
                    v-if="turn.prompt"
                    class="markdown user-markdown"
                    v-html="renderPrompt(turn)"
                  ></div>
                  <div v-if="imagesFor(turn.id).length" class="attachments">
                    <template
                      v-for="img in imagesFor(turn.id)"
                      :key="img.id ?? imageEntryIndex(img)"
                    >
                      <button
                        v-if="imageSrc(img)"
                        class="thumb"
                        type="button"
                        :title="`${t('Attached image')} #${imageNumber(img)}`"
                        @click="openLightbox(img)"
                      >
                        <img
                          :src="imageSrc(img)"
                          :alt="`${t('Attached image')} ${imageNumber(img)}`"
                          loading="lazy"
                        />
                      </button>
                      <div
                        v-else
                        class="thumb thumb-state"
                        :class="{ missing: archive.missing[img.id] }"
                      >
                        <LoaderCircle
                          v-if="archive.loadingItems[img.id]"
                          class="spin"
                          :size="16"
                          aria-hidden="true"
                        />
                        <template v-else>
                          <ImageIcon :size="15" aria-hidden="true" />
                          <span>{{ t("Unavailable") }}</span>
                        </template>
                      </div>
                    </template>
                  </div>
                </div>

                <div class="assistant-area">
                  <template
                    v-for="guidance in Array.isArray(turn.guidance)
                      ? turn.guidance
                      : []"
                    :key="
                      guidance.id ?? `${turn.id}:guidance:${guidance.prompt}`
                    "
                  >
                    <div class="guidance">
                      <div class="guidance-label">
                        <Sparkles :size="11" aria-hidden="true" />
                        {{ t("Guidance") }}
                      </div>
                      <div
                        class="markdown guidance-markdown"
                        v-html="renderMarkdown(guidance.prompt)"
                      ></div>
                    </div>
                  </template>

                  <template
                    v-for="detail in thoughtsFor(turn.id)"
                    :key="detail.key"
                  >
                    <div
                      class="thinking"
                      :class="{ active: thinkingActive(detail, turn) }"
                    >
                      <button
                        class="thinking-head"
                        type="button"
                        :aria-expanded="isThinkingOpen(detail)"
                        @click="toggleThinking(detail)"
                      >
                        <Brain :size="14" aria-hidden="true" />
                        <span class="thinking-label">
                          {{
                            thinkingActive(detail, turn)
                              ? t("Thinking")
                              : t("Thought")
                          }}
                        </span>
                        <span class="thinking-preview">
                          {{
                            thinkingPreview(
                              detail,
                              thinkingActive(detail, turn),
                            )
                          }}
                        </span>
                        <LoaderCircle
                          v-if="thinkingActive(detail, turn)"
                          class="spin"
                          :size="13"
                          aria-hidden="true"
                        />
                        <span
                          v-else-if="formatDuration(detail.durationMs)"
                          class="thinking-time"
                        >
                          {{ formatDuration(detail.durationMs) }}
                        </span>
                        <ChevronRight
                          class="chevron"
                          :class="{ open: isThinkingOpen(detail) }"
                          :size="14"
                          aria-hidden="true"
                        />
                      </button>
                      <div v-if="isThinkingOpen(detail)" class="thinking-body">
                        {{ detail.thinking || "…" }}
                      </div>
                    </div>
                  </template>

                  <div v-if="toolsFor(turn).length" class="tools">
                    <div
                      v-for="step in toolsFor(turn)"
                      :key="stepKey(step, turn.id)"
                      class="tool"
                    >
                      <button
                        class="tool-row"
                        type="button"
                        :aria-expanded="isToolOpen(turn.id, step)"
                        :title="`${t('Tool')} ${step.name ?? 'call'}`"
                        @click="toggleTool(turn, step)"
                      >
                        <component
                          :is="toolIcon(step.name)"
                          class="tool-icon"
                          :size="14"
                          aria-hidden="true"
                        />
                        <span class="tool-name">{{ step.name || "tool" }}</span>
                        <span class="tool-arg">
                          {{ toolSummary(stepCall(turn.id, step.index)) }}
                        </span>
                        <span
                          class="tool-meta"
                          :class="{
                            failed: isToolFailed(step),
                            stopped: isToolStopped(step),
                          }"
                        >
                          <span v-if="isToolFailed(step)" class="tool-failed">
                            <AlertTriangle :size="12" aria-hidden="true" />
                            {{ t("Failed") }}
                          </span>
                          <span
                            v-else-if="isToolStopped(step)"
                            class="tool-stopped"
                          >
                            {{ t("Stopped") }}
                          </span>
                          <LoaderCircle
                            v-if="isToolRunning(step)"
                            class="spin"
                            :size="12"
                            aria-hidden="true"
                          />
                          <span
                            v-if="stepDuration(turn.id, step)"
                            class="tool-duration"
                          >
                            {{ stepDuration(turn.id, step) }}
                          </span>
                        </span>
                        <ChevronDown
                          class="chevron tool-chevron"
                          :class="{ open: isToolOpen(turn.id, step) }"
                          :size="14"
                          aria-hidden="true"
                        />
                      </button>

                      <div v-if="isToolOpen(turn.id, step)" class="tool-detail">
                        <div
                          v-if="
                            toolIsLoading(turn.id, step) &&
                            !stepHasDetails(turn.id, step.index) &&
                            !previewBlocks(stepPreview(turn.id, step.index))
                              .length
                          "
                          class="detail-loading"
                        >
                          <LoaderCircle
                            class="spin"
                            :size="14"
                            aria-hidden="true"
                          />
                          {{ t("Loading details…") }}
                        </div>
                        <template v-else>
                          <div
                            v-if="stepInput(turn.id, step.index)"
                            class="detail-block"
                          >
                            <div class="detail-label">{{ t("Input") }}</div>
                            <pre>{{ stepInput(turn.id, step.index) }}</pre>
                          </div>

                          <div
                            v-if="stepError(turn.id, step.index)"
                            class="detail-block detail-error"
                          >
                            <div class="detail-label">{{ t("Error") }}</div>
                            <pre>{{ stepError(turn.id, step.index) }}</pre>
                          </div>

                          <div
                            v-if="stepOutput(turn.id, step.index)"
                            class="detail-block"
                          >
                            <div class="detail-label">{{ t("Result") }}</div>
                            <pre>{{ stepOutput(turn.id, step.index) }}</pre>
                          </div>

                          <div
                            v-for="(block, bi) in previewBlocks(
                              stepPreview(turn.id, step.index),
                            )"
                            :key="bi"
                            class="preview-block"
                          >
                            <div v-if="block.kind === 'diff'" class="diff-card">
                              <div class="diff-head">
                                <FileDiff :size="13" aria-hidden="true" />
                                <span class="diff-path">
                                  {{ block.path || t("Diff") }}
                                </span>
                                <span class="diff-stats">
                                  <span class="diff-added">
                                    +{{ block.added ?? 0 }}
                                  </span>
                                  <span class="diff-removed">
                                    −{{ block.removed ?? 0 }}
                                  </span>
                                </span>
                                <span
                                  v-if="block.truncated"
                                  class="diff-truncated"
                                >
                                  {{ t("truncated") }}
                                </span>
                              </div>
                              <div
                                v-if="block.hunks && block.hunks.length"
                                class="diff-table"
                              >
                                <template
                                  v-for="(hunk, hi) in block.hunks"
                                  :key="hi"
                                >
                                  <div class="hunk-head">
                                    {{ hunkLabel(hunk) }}
                                  </div>
                                  <div
                                    v-for="(line, li) in Array.isArray(
                                      hunk?.lines,
                                    )
                                      ? hunk.lines
                                      : []"
                                    :key="li"
                                    class="diff-line"
                                    :class="diffLineKind(line)"
                                  >
                                    <span class="ln">
                                      {{ line.old_line ?? line.oldLine ?? "" }}
                                    </span>
                                    <span class="ln">
                                      {{ line.new_line ?? line.newLine ?? "" }}
                                    </span>
                                    <span class="diff-sign">
                                      {{ diffLineSign(line) }}
                                    </span>
                                    <span class="diff-code">
                                      {{ diffLineText(line) }}
                                    </span>
                                  </div>
                                </template>
                              </div>
                              <div v-else class="diff-empty">
                                {{ translate(block.note || "No diff hunks") }}
                              </div>
                            </div>
                            <div v-else class="preview-note">
                              {{ block.text }}
                            </div>
                          </div>

                          <div
                            v-if="
                              !stepHasDetails(turn.id, step.index) &&
                              !previewBlocks(stepPreview(turn.id, step.index))
                                .length
                            "
                            class="detail-empty"
                          >
                            {{ t("No details available for this tool call.") }}
                          </div>
                        </template>
                      </div>
                    </div>
                  </div>

                  <div
                    v-if="turn.output"
                    class="markdown assistant-output"
                    v-html="renderMarkdown(turn.output)"
                  ></div>

                  <div v-if="turn.error" class="error-box" role="alert">
                    <AlertTriangle :size="14" aria-hidden="true" />
                    <span>{{ turn.error }}</span>
                  </div>

                  <div
                    v-if="turnNote(turn)"
                    class="turn-note"
                    :class="statusKey(turn.status)"
                  >
                    {{ turnNote(turn) }}
                  </div>

                  <div v-if="isRunning(turn)" class="active" aria-live="polite">
                    <span class="active-dot" aria-hidden="true"></span>
                    <span>{{ activeLabel(turn) }}</span>
                  </div>
                </div>
              </template>
            </li>
          </ol>
        </div>
      </div>

      <button
        v-if="!atBottom && !searchActive"
        class="jump-btn"
        type="button"
        @click="jumpToBottom"
      >
        <ArrowDown :size="13" aria-hidden="true" />
        <span>{{ hasNew ? t("New messages") : t("Jump to latest") }}</span>
      </button>
    </div>

    <Teleport to="body">
      <div
        v-if="lightbox"
        class="lightbox"
        role="dialog"
        aria-modal="true"
        :aria-label="t('Attached image preview')"
        @click.self="closeLightbox"
      >
        <button
          class="lightbox-close"
          type="button"
          :aria-label="t('Close image preview')"
          :title="t('Close')"
          @click="closeLightbox"
        >
          <X :size="18" aria-hidden="true" />
        </button>
        <img class="lightbox-image" :src="lightbox.src" :alt="lightbox.alt" />
      </div>
    </Teleport>
  </section>
</template>

<style scoped>
.timeline {
  flex: 1 1 0;
  height: 100%;
  min-height: 0;
  min-width: 0;
  width: 100%;
  display: flex;
  flex-direction: column;
  background: var(--bg);
  color: var(--fg);
  font-size: 14px;
  line-height: 1.55;
}

.timeline *,
.timeline *::before,
.timeline *::after {
  box-sizing: border-box;
}

.bar {
  flex: none;
  background: var(--bg);
}

.bar-inner {
  max-width: 840px;
  margin: 0 auto;
  padding: 10px 24px 4px;
  display: flex;
  align-items: center;
  justify-content: flex-end;
  gap: 8px;
}

.search-box {
  position: relative;
  flex: 0 1 240px;
  min-width: 0;
  transition: flex-basis 0.18s ease;
}

.search-box:focus-within {
  flex-basis: 340px;
}

.search-icon {
  position: absolute;
  left: 10px;
  top: 50%;
  transform: translateY(-50%);
  color: var(--muted);
  opacity: 0.85;
  pointer-events: none;
}

.search-input {
  width: 100%;
  height: 30px;
  padding: 0 28px 0 30px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--fg);
  font: inherit;
  font-size: 12.5px;
  outline: none;
  transition:
    border-color 0.14s ease,
    background-color 0.14s ease,
    box-shadow 0.14s ease;
}

.search-input::placeholder {
  color: var(--muted);
}

.search-input:focus {
  border-color: var(--accent);
  background: var(--surface);
  box-shadow: 0 0 0 3px var(--soft);
}

.search-input::-webkit-search-cancel-button {
  display: none;
}

.clear-search {
  position: absolute;
  right: 4px;
  top: 50%;
  transform: translateY(-50%);
  width: 22px;
  height: 22px;
  padding: 0;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 0;
  border-radius: 999px;
  background: transparent;
  color: var(--muted);
  cursor: pointer;
}

.clear-search:hover {
  background: var(--surface-hover);
  color: var(--fg);
}

.match-count {
  flex: none;
  padding: 2px 8px;
  border-radius: 999px;
  background: var(--soft);
  color: var(--accent);
  font-size: 11px;
  font-weight: 600;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.older-btn {
  flex: none;
  height: 30px;
  padding: 0 11px;
  display: inline-flex;
  align-items: center;
  gap: 5px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--fg-secondary);
  font: inherit;
  font-size: 12px;
  font-weight: 550;
  cursor: pointer;
  white-space: nowrap;
}

.older-btn:hover:not(:disabled) {
  background: var(--surface-hover);
  border-color: var(--line-strong);
  color: var(--fg);
}

.older-btn:disabled {
  cursor: default;
  color: var(--muted);
  opacity: 0.7;
}

.main {
  position: relative;
  flex: 1 1 auto;
  min-height: 0;
  display: flex;
  flex-direction: column;
}

.scroller {
  flex: 1 1 auto;
  min-height: 0;
  overflow-y: auto;
  overscroll-behavior: contain;
  scrollbar-width: thin;
  scrollbar-color: var(--line-strong) transparent;
}

.scroller::-webkit-scrollbar {
  width: 8px;
}

.scroller::-webkit-scrollbar-thumb {
  background: var(--line-strong);
  border-radius: 999px;
  border: 2px solid var(--bg);
}

.stack {
  width: 100%;
  max-width: 840px;
  margin: 0 auto;
  padding: 14px 24px 36px;
}

.empty {
  min-height: 260px;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 10px;
  padding: 40px 16px;
  text-align: center;
  color: var(--muted);
  font-size: 13px;
}

.empty p {
  margin: 0;
  color: var(--fg);
  font-size: 14.5px;
  font-weight: 600;
}

.empty span {
  max-width: 320px;
  line-height: 1.55;
}

.empty-btn {
  margin-top: 4px;
  padding: 6px 12px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 12.5px;
  font-weight: 550;
  cursor: pointer;
}

.empty-btn:hover {
  background: var(--surface-hover);
}

.turns {
  list-style: none;
  margin: 0;
  padding: 0;
  display: flex;
  flex-direction: column;
  gap: 28px;
}

.turn {
  display: flex;
  flex-direction: column;
  gap: 12px;
  min-width: 0;
}

.user-bubble {
  align-self: flex-end;
  margin-left: auto;
  max-width: min(84%, 640px);
  min-width: 0;
  padding: 10px 15px;
  border: 1px solid var(--user-border);
  border-radius: 18px 18px 4px 18px;
  background: var(--user-bg);
  color: var(--fg);
  box-shadow: var(--shadow-xs);
  overflow-wrap: anywhere;
}

.user-bubble.is-queued {
  background: var(--bg-subtle);
  border-style: dashed;
  border-color: var(--line-strong);
  box-shadow: none;
}

.user-bubble.is-steering {
  background: var(--soft);
  border-color: color-mix(in srgb, var(--accent) 45%, var(--line));
  box-shadow: var(--shadow-xs);
}

.user-bubble.is-steering .queued-foot {
  border-top-color: color-mix(in srgb, var(--accent) 28%, var(--line));
}

.user-bubble.is-steering .queued-label {
  color: var(--accent);
}

.assistant-area {
  display: flex;
  flex-direction: column;
  gap: 10px;
  min-width: 0;
}

.markdown {
  overflow-wrap: anywhere;
}

.markdown :deep(p) {
  margin: 0.65em 0;
}

.markdown :deep(p:first-child) {
  margin-top: 0;
}

.markdown :deep(p:last-child) {
  margin-bottom: 0;
}

.markdown :deep(a) {
  color: var(--accent);
  text-decoration: underline;
  text-underline-offset: 2px;
}

.markdown :deep(h1),
.markdown :deep(h2),
.markdown :deep(h3),
.markdown :deep(h4) {
  margin: 1em 0 0.45em;
  line-height: 1.3;
  font-weight: 650;
  letter-spacing: -0.015em;
  color: var(--fg);
}

.markdown :deep(h1) {
  font-size: 1.28em;
}

.markdown :deep(h2) {
  font-size: 1.16em;
}

.markdown :deep(h3) {
  font-size: 1.06em;
}

.markdown :deep(ul),
.markdown :deep(ol) {
  margin: 0.55em 0;
  padding-left: 1.4em;
}

.markdown :deep(li) {
  margin: 0.24em 0;
}

.markdown :deep(code) {
  padding: 0.14em 0.4em;
  border-radius: 5px;
  background: var(--panel);
  border: 1px solid var(--line);
  font-family: var(--font-mono);
  font-size: 0.87em;
}

.markdown :deep(pre) {
  margin: 0.65em 0;
  padding: 12px 14px;
  border: 1px solid var(--line);
  border-radius: 10px;
  background: var(--bg-subtle);
  overflow-x: auto;
  font-family: var(--font-mono);
  font-size: 12.5px;
  line-height: 1.55;
}

.markdown :deep(pre code) {
  padding: 0;
  border: 0;
  background: transparent;
  font-size: inherit;
}

.markdown :deep(blockquote) {
  margin: 0.65em 0;
  padding: 2px 0 2px 12px;
  border-left: 3px solid var(--accent);
  color: var(--fg-secondary);
}

.markdown :deep(hr) {
  border: 0;
  border-top: 1px solid var(--line);
  margin: 1em 0;
}

.markdown :deep(table) {
  display: block;
  max-width: 100%;
  overflow-x: auto;
  border-collapse: collapse;
  font-size: 12.5px;
  margin: 0.65em 0;
}

.markdown :deep(th),
.markdown :deep(td) {
  padding: 6px 10px;
  border: 1px solid var(--line);
  text-align: left;
}

.markdown :deep(th) {
  background: var(--bg-subtle);
  font-weight: 600;
}

.markdown :deep(img) {
  max-width: 100%;
  border-radius: 8px;
}

.markdown :deep(.blocked-image) {
  display: inline-flex;
  align-items: center;
  padding: 1px 7px;
  border: 1px dashed var(--line-strong);
  border-radius: 5px;
  color: var(--muted);
  font-size: 0.86em;
}

.user-markdown {
  font-size: 14px;
  line-height: 1.55;
}

.user-markdown :deep(.image-chip) {
  display: inline-block;
  padding: 0 6px;
  border: 1px solid var(--line);
  border-radius: 5px;
  background: var(--surface);
  color: var(--fg-secondary);
  font-size: 0.85em;
  line-height: 1.5;
}

.attachments {
  display: flex;
  flex-wrap: wrap;
  gap: 8px;
  margin-top: 8px;
}

.thumb {
  width: 76px;
  height: 76px;
  padding: 0;
  border: 1px solid var(--line);
  border-radius: 9px;
  overflow: hidden;
  background: var(--surface);
  cursor: zoom-in;
  display: block;
  box-shadow: var(--shadow-xs);
}

.thumb img {
  width: 100%;
  height: 100%;
  object-fit: cover;
  display: block;
}

.thumb-state {
  cursor: default;
  display: flex;
  flex-direction: column;
  align-items: center;
  justify-content: center;
  gap: 3px;
  color: var(--muted);
  font-size: 9.5px;
  text-align: center;
}

.queued-foot {
  display: flex;
  align-items: center;
  gap: 8px;
  margin-top: 8px;
  padding-top: 7px;
  border-top: 1px dashed var(--line-strong);
  color: var(--muted);
  font-size: 11.5px;
}

.queued-label {
  display: inline-flex;
  align-items: center;
  gap: 4px;
}

.withdraw-btn {
  margin-left: auto;
  padding: 3px 9px;
  display: inline-flex;
  align-items: center;
  gap: 4px;
  border: 1px solid var(--line);
  border-radius: 6px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 11.5px;
  font-weight: 550;
  cursor: pointer;
}

.withdraw-btn:hover:not(:disabled) {
  background: var(--danger-soft);
  border-color: color-mix(in srgb, var(--danger) 40%, var(--line));
  color: var(--danger);
}

.withdraw-btn:disabled {
  opacity: 0.65;
  cursor: default;
}

.guidance {
  align-self: flex-end;
  max-width: min(84%, 620px);
  margin-left: auto;
  padding: 8px 13px;
  border: 1px solid var(--line);
  border-radius: 12px;
  background: var(--bg-subtle);
  min-width: 0;
}

.guidance-label {
  display: flex;
  align-items: center;
  gap: 4px;
  margin-bottom: 3px;
  color: var(--accent);
  font-size: 10px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.guidance-markdown {
  font-size: 13.5px;
  line-height: 1.5;
}

.thinking {
  min-width: 0;
}

.thinking-head {
  width: 100%;
  padding: 5px 9px;
  border: 1px solid transparent;
  border-radius: 8px;
  background: transparent;
  color: var(--muted);
  font: inherit;
  font-size: 12.5px;
  text-align: left;
  display: flex;
  align-items: center;
  gap: 7px;
  cursor: pointer;
}

.thinking-head:hover {
  background: var(--bg-subtle);
  border-color: var(--line);
  color: var(--fg);
}

.thinking.active .thinking-head > svg:first-child {
  color: var(--accent);
}

.thinking-label {
  flex: none;
  color: var(--fg-secondary);
  font-size: 12px;
  font-weight: 600;
}

.thinking-preview {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--muted);
}

.thinking-time {
  flex: none;
  font-family: var(--font-mono);
  font-size: 11px;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}

.thinking-body {
  margin: 4px 0 4px 10px;
  padding: 10px 13px;
  max-height: 280px;
  overflow: auto;
  border: 1px solid var(--line);
  border-left: 3px solid var(--line-strong);
  border-radius: 4px 10px 10px 4px;
  background: var(--bg-subtle);
  color: var(--fg-secondary);
  font-size: 12.5px;
  line-height: 1.6;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.chevron {
  flex: none;
  color: var(--muted);
  transition: transform 0.15s ease;
}

.chevron.open {
  transform: rotate(90deg);
}

.chevron.tool-chevron.open {
  transform: rotate(180deg);
}

.tools {
  border: 1px solid var(--line);
  border-radius: 11px;
  overflow: hidden;
  background: var(--surface);
  box-shadow: var(--shadow-xs);
  min-width: 0;
}

.tool + .tool {
  border-top: 1px solid var(--line);
}

.tool-row {
  width: 100%;
  min-width: 0;
  min-height: 36px;
  padding: 7px 12px;
  border: 0;
  border-radius: 0;
  background: transparent;
  color: var(--fg);
  font: inherit;
  font-size: 12.5px;
  line-height: 1.35;
  text-align: left;
  display: flex;
  align-items: center;
  gap: 8px;
  cursor: pointer;
}

.tool-row:hover {
  background: var(--bg-subtle);
}

.tool-icon {
  flex: none;
  color: var(--accent);
  opacity: 0.85;
}

.tool-name {
  flex: none;
  max-width: 36%;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  font-family: var(--font-mono);
  font-size: 12px;
  font-weight: 600;
  color: var(--fg);
}

.tool-arg {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11.5px;
}

.tool-meta {
  flex: none;
  margin-left: auto;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11px;
  font-variant-numeric: tabular-nums;
  white-space: nowrap;
}

.tool-meta.failed {
  color: var(--danger);
}

.tool-failed {
  display: inline-flex;
  align-items: center;
  gap: 3px;
  padding: 1px 6px;
  border-radius: 999px;
  background: var(--danger-soft);
  font-family: var(--font-sans);
  font-weight: 600;
}

.tool-meta.failed .tool-duration {
  color: var(--danger);
  opacity: 0.85;
}

.tool-meta.stopped {
  opacity: 0.8;
}

.tool-detail {
  padding: 11px 13px 13px;
  border-top: 1px solid var(--line);
  background: var(--bg-subtle);
  display: flex;
  flex-direction: column;
  gap: 10px;
  font-size: 12px;
  min-width: 0;
}

.detail-loading,
.detail-empty {
  display: flex;
  align-items: center;
  gap: 6px;
  color: var(--muted);
  font-size: 12px;
}

.detail-block {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
}

.detail-label {
  color: var(--muted);
  font-size: 10px;
  font-weight: 650;
  letter-spacing: 0.06em;
  text-transform: uppercase;
}

.detail-block pre {
  margin: 0;
  padding: 9px 11px;
  max-height: 260px;
  overflow: auto;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--fg);
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.55;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.detail-error .detail-label {
  color: var(--danger);
}

.detail-error pre {
  border-color: color-mix(in srgb, var(--danger) 35%, var(--line));
  background: var(--danger-soft);
  color: var(--danger);
}

.preview-block {
  min-width: 0;
}

.preview-note {
  padding: 7px 10px;
  border: 1px solid var(--line);
  border-radius: 8px;
  background: var(--surface);
  color: var(--muted);
  font-size: 12px;
}

.diff-card {
  border: 1px solid var(--line);
  border-radius: 9px;
  overflow: hidden;
  background: var(--surface);
  min-width: 0;
}

.diff-head {
  display: flex;
  align-items: center;
  gap: 6px;
  padding: 7px 10px;
  border-bottom: 1px solid var(--line);
  background: var(--bg-subtle);
  color: var(--muted);
  font-size: 11.5px;
  min-width: 0;
}

.diff-path {
  flex: 1 1 auto;
  min-width: 0;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
  color: var(--fg);
  font-family: var(--font-mono);
  font-weight: 550;
}

.diff-stats {
  flex: none;
  display: inline-flex;
  gap: 6px;
  font-family: var(--font-mono);
  font-weight: 600;
  font-variant-numeric: tabular-nums;
}

.diff-added {
  color: var(--accent);
}

.diff-removed {
  color: var(--danger);
}

.diff-truncated {
  flex: none;
  font-size: 10.5px;
  color: var(--muted);
}

.diff-table {
  overflow-x: auto;
  padding-bottom: 2px;
}

.hunk-head {
  padding: 4px 10px;
  background: var(--panel);
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 11px;
  white-space: pre;
}

.diff-line {
  display: flex;
  width: max-content;
  min-width: 100%;
  align-items: stretch;
  font-family: var(--font-mono);
  font-size: 11.5px;
  line-height: 1.55;
  color: var(--fg);
}

.diff-line .ln {
  flex: none;
  width: 36px;
  padding-right: 6px;
  text-align: right;
  color: var(--muted);
  opacity: 0.7;
  user-select: none;
  font-variant-numeric: tabular-nums;
}

.diff-sign {
  flex: none;
  width: 16px;
  text-align: center;
  user-select: none;
}

.diff-code {
  flex: 1 1 auto;
  min-width: 0;
  padding-right: 12px;
  white-space: pre;
}

.diff-line.added {
  background: color-mix(in srgb, var(--live) 12%, transparent);
}

.diff-line.added .diff-sign {
  color: var(--live);
}

.diff-line.removed {
  background: var(--danger-soft);
}

.diff-line.removed .diff-sign {
  color: var(--danger);
}

.diff-empty {
  padding: 8px 10px;
  color: var(--muted);
  font-size: 11.5px;
}

.assistant-output {
  font-size: 14.5px;
  line-height: 1.68;
  color: var(--fg);
  min-width: 0;
}

.error-box {
  display: flex;
  align-items: flex-start;
  gap: 8px;
  padding: 10px 12px;
  border: 1px solid color-mix(in srgb, var(--danger) 35%, var(--line));
  border-radius: 10px;
  background: var(--danger-soft);
  color: var(--danger);
  font-size: 12.5px;
  line-height: 1.5;
  white-space: pre-wrap;
  overflow-wrap: anywhere;
}

.error-box svg {
  flex: none;
  margin-top: 2px;
}

.turn-note {
  align-self: flex-start;
  padding: 2px 8px;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--bg-subtle);
  color: var(--muted);
  font-size: 11.5px;
  font-weight: 550;
}

.turn-note.failed {
  border-color: color-mix(in srgb, var(--danger) 35%, var(--line));
  background: var(--danger-soft);
  color: var(--danger);
}

.active {
  display: flex;
  align-items: center;
  gap: 8px;
  padding: 2px 0;
  color: var(--muted);
  font-size: 12.5px;
  font-weight: 500;
}

.active-dot {
  width: 7px;
  height: 7px;
  border-radius: 50%;
  background: var(--accent);
  flex: none;
  animation: pulse 1.2s ease-in-out infinite;
}

.jump-btn {
  position: absolute;
  left: 50%;
  bottom: 14px;
  transform: translateX(-50%);
  z-index: 5;
  display: inline-flex;
  align-items: center;
  gap: 6px;
  padding: 7px 13px;
  border: 1px solid var(--line-strong);
  border-radius: 999px;
  background: var(--surface);
  color: var(--fg);
  font: inherit;
  font-size: 12px;
  font-weight: 560;
  cursor: pointer;
  box-shadow: var(--shadow-md);
  white-space: nowrap;
}

.jump-btn:hover {
  background: var(--surface-hover);
}

.spin {
  animation: spin 0.9s linear infinite;
}

@keyframes spin {
  to {
    transform: rotate(360deg);
  }
}

@keyframes pulse {
  0%,
  100% {
    opacity: 0.35;
    transform: scale(0.85);
  }
  50% {
    opacity: 1;
    transform: scale(1);
  }
}

.lightbox {
  position: fixed;
  inset: 0;
  z-index: 100;
  padding: 24px;
  display: flex;
  align-items: center;
  justify-content: center;
  background: rgba(9, 14, 24, 0.78);
  backdrop-filter: blur(4px);
}

.lightbox-image {
  max-width: 100%;
  max-height: 100%;
  border: 1px solid var(--line);
  border-radius: 12px;
  box-shadow: var(--shadow-lg);
  object-fit: contain;
}

.lightbox-close {
  position: absolute;
  top: 16px;
  right: 16px;
  width: 36px;
  height: 36px;
  padding: 0;
  display: inline-flex;
  align-items: center;
  justify-content: center;
  border: 1px solid var(--line);
  border-radius: 999px;
  background: var(--surface);
  color: var(--fg);
  box-shadow: var(--shadow-sm);
  cursor: pointer;
}

.lightbox-close:hover {
  background: var(--surface-hover);
}

@media (max-width: 640px) {
  .bar-inner {
    padding: 8px 12px 2px;
    gap: 6px;
  }

  .search-box,
  .search-box:focus-within {
    flex: 1 1 auto;
  }

  .stack {
    padding: 12px 12px 32px;
  }

  .turns {
    gap: 20px;
  }

  .user-bubble {
    max-width: 90%;
    padding: 9px 13px;
  }

  .tool-row {
    gap: 6px;
    padding: 7px 10px;
  }

  .tool-name {
    max-width: 42%;
  }

  .thumb {
    width: 68px;
    height: 68px;
  }

  .older-btn {
    padding: 0 9px;
  }

  .match-count {
    display: none;
  }
}

@media (prefers-reduced-motion: reduce) {
  .spin,
  .active-dot {
    animation-duration: 0.01ms !important;
    animation-iteration-count: 1 !important;
  }

  .chevron,
  .search-box {
    transition: none;
  }
}
</style>
