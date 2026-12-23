// On-demand history details. Only public detail rows are accepted: thinking
// rows keep their published summary text and never carry opaque model data.
import { rpc, type Detail, type DetailKind } from "./sync";

export const MAX_DETAIL_TURNS = 64;

export type DetailRequester = <T = unknown>(request: unknown) => Promise<T>;

export interface DetailQuery {
  session: string;
  agent?: string;
  turns: string[];
  focus?: DetailKind;
}

export interface DetailContext {
  session: string;
  agent?: string;
  revision: number;
}

function isRecord(value: unknown): value is Record<string, any> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

function finiteNonNegative(value: unknown): number | undefined {
  return typeof value === "number" && Number.isFinite(value) && value >= 0
    ? value
    : undefined;
}

export function isDetailKind(value: unknown): value is DetailKind {
  if (value === "Thinking") return true;
  if (!isRecord(value)) return false;
  const keys = Object.keys(value);
  if (keys.length !== 1) return false;
  const key = keys[0];
  if (key !== "Call" && key !== "Result") return false;
  return Number.isInteger(value[key]) && value[key] >= 0;
}

/** Call(i) and Result(i) both resolve the same tool pair. */
export function focusKey(focus: DetailKind): string {
  if (focus === "Thinking") return "thinking";
  if ("Call" in focus) return `tool:${focus.Call}`;
  return `tool:${focus.Result}`;
}

export function uniqueTurnIds(turns: readonly string[]): string[] {
  const seen = new Set<string>();
  const result: string[] = [];
  for (const value of turns) {
    const turn = String(value ?? "").trim();
    if (!turn || seen.has(turn)) continue;
    seen.add(turn);
    result.push(turn);
  }
  return result;
}

export function chunkTurnIds(
  turns: readonly string[],
  size: number = MAX_DETAIL_TURNS,
): string[][] {
  const limit = Math.max(1, Math.min(MAX_DETAIL_TURNS, Math.floor(size)));
  const ids = uniqueTurnIds(turns);
  const chunks: string[][] = [];
  for (let index = 0; index < ids.length; index += limit) {
    chunks.push(ids.slice(index, index + limit));
  }
  return chunks;
}

function publicAnchor(raw: unknown): Detail["at"] {
  if (!isRecord(raw)) return { offset: 0, seq: 0 };
  return {
    offset: finiteNonNegative(raw.offset) ?? 0,
    seq: finiteNonNegative(raw.seq) ?? 0,
  };
}

/**
 * Keep only public detail fields. For thinking rows only the already published
 * summary text is forwarded; reasoning blobs and other opaque model fields are
 * dropped instead of reaching the UI.
 */
export function sanitizeDetailRow(
  raw: unknown,
  allowedTurns?: ReadonlySet<string>,
): Detail | null {
  if (!isRecord(raw)) return null;
  if (typeof raw.turn !== "string" || !raw.turn) return null;
  if (allowedTurns && !allowedTurns.has(raw.turn)) return null;
  if (!isDetailKind(raw.kind)) return null;
  if (typeof raw.text !== "string") return null;
  const row: Detail = {
    at: publicAnchor(raw.at),
    turn: raw.turn,
    kind: raw.kind,
    text: raw.text,
  };
  if (raw.kind !== "Thinking") {
    if (raw.preview !== undefined) row.preview = raw.preview;
  }
  const started = finiteNonNegative(raw.started_ms);
  if (started !== undefined) row.started_ms = started;
  const elapsed = finiteNonNegative(raw.elapsed_ms);
  if (elapsed !== undefined) row.elapsed_ms = elapsed;
  return row;
}

function cleanQuery(query: DetailQuery): DetailQuery {
  const turns = uniqueTurnIds(query.turns ?? []);
  if (!query.session) throw new Error("details request requires a session");
  if (turns.length === 0) throw new Error("details request requires turns");
  if (turns.length > MAX_DETAIL_TURNS) {
    throw new Error(
      `details request accepts at most ${MAX_DETAIL_TURNS} turns`,
    );
  }
  const clean: DetailQuery = { session: query.session, turns };
  if (query.agent) clean.agent = query.agent;
  if (query.focus !== undefined) {
    if (!isDetailKind(query.focus)) {
      throw new Error("invalid detail focus");
    }
    clean.focus = query.focus;
  }
  return clean;
}

export async function requestDetails(
  query: DetailQuery,
  requester: DetailRequester = rpc,
): Promise<Detail[]> {
  const clean = cleanQuery(query);
  const request: Record<string, unknown> = {
    op: "details",
    session: clean.session,
    turns: clean.turns,
  };
  if (clean.agent) request.agent = clean.agent;
  if (clean.focus !== undefined) request.focus = clean.focus;
  const reply = await requester<Record<string, unknown>>(request);
  if (!isRecord(reply)) throw new Error("invalid details reply");
  if (reply.type !== undefined && reply.type !== "details") {
    throw new Error("unexpected details reply");
  }
  if (reply.session !== clean.session) {
    throw new Error("details reply belongs to another session");
  }
  if (reply.reset !== false) throw new Error("details reply must not reset");
  if (!Array.isArray(reply.rows)) throw new Error("details reply has no rows");
  const allowed = new Set(clean.turns);
  const rows: Detail[] = [];
  for (const raw of reply.rows) {
    const row = sanitizeDetailRow(raw, allowed);
    if (row) rows.push(row);
  }
  return rows;
}

export interface DetailBookOptions {
  context: () => DetailContext;
  requester?: DetailRequester;
  onChange?: (rows: Detail[]) => void;
}

function contextKey(context: DetailContext): string {
  return `${context.session}\u0000${context.agent ?? ""}\u0000${context.revision}`;
}

/**
 * Tracks batched history detail pages and targeted focus requests for one
 * view. Replies are applied only when the session, agent and reset revision
 * still match the request, so stale live resets/reconnects or a switch cannot
 * leak rows into another view.
 */
export class DetailBook {
  private rows: Detail[] = [];
  private generation = 0;
  private key = "";
  private batchRequested = new Set<string>();
  private batchPending = new Set<string>();
  private focusRequested = new Set<string>();
  private focusPending = new Map<string, Promise<void>>();
  private requester: DetailRequester;
  private context: () => DetailContext;
  private onChange?: (rows: Detail[]) => void;

  constructor(options: DetailBookOptions) {
    this.context = options.context;
    this.requester = options.requester ?? rpc;
    this.onChange = options.onChange;
    this.key = contextKey(this.currentContext());
  }

  private currentContext(): DetailContext {
    const raw = this.context();
    return {
      session: raw?.session ?? "",
      agent: raw?.agent || undefined,
      revision: Number.isFinite(raw?.revision) ? Number(raw?.revision) : 0,
    };
  }

  private refresh(): {
    context: DetailContext;
    generation: number;
    key: string;
  } {
    const context = this.currentContext();
    const key = contextKey(context);
    if (key !== this.key) {
      this.key = key;
      this.generation++;
      this.rows = [];
      this.batchRequested.clear();
      this.batchPending.clear();
      this.focusRequested.clear();
      this.focusPending.clear();
      this.onChange?.(this.rows);
    }
    return { context, generation: this.generation, key: this.key };
  }

  /** Drop cached rows/pending bookkeeping and notify the view. */
  refreshNow(): void {
    this.key = "";
    this.refresh();
  }

  /** Drop cached rows immediately when session, agent or revision changed. */
  refreshIfChanged(): void {
    this.refresh();
  }

  get currentRows(): Detail[] {
    return this.rows;
  }

  private stillCurrent(generation: number, key: string): boolean {
    const context = this.currentContext();
    if (contextKey(context) !== key) {
      this.refresh();
      return false;
    }
    return this.generation === generation && this.key === key;
  }

  private append(rows: Detail[]): void {
    if (!rows.length) return;
    this.rows = [...this.rows, ...rows];
    this.onChange?.(this.rows);
  }

  private fetchRows(
    context: DetailContext,
    turns: string[],
    focus?: DetailKind,
  ): Promise<Detail[]> {
    const query: DetailQuery = { session: context.session, turns };
    if (context.agent) query.agent = context.agent;
    if (focus !== undefined) query.focus = focus;
    return requestDetails(query, this.requester);
  }

  /**
   * Batch-fetch details for loaded turns that lack them. The caller supplies
   * `hasDetails` so rows coming from live frames or the archive count as
   * already present.
   */
  async ensureTurns(
    turns: readonly string[],
    hasDetails: (turn: string) => boolean,
  ): Promise<void> {
    const { context, generation, key } = this.refresh();
    if (!context.session) return;
    const candidates = uniqueTurnIds(turns).filter(
      (turn) =>
        !hasDetails(turn) &&
        !this.batchRequested.has(turn) &&
        !this.batchPending.has(turn),
    );
    if (!candidates.length) return;
    const chunks = chunkTurnIds(candidates);
    const tasks = chunks.map(async (chunk) => {
      for (const turn of chunk) this.batchPending.add(turn);
      try {
        const rows = await this.fetchRows(context, chunk);
        if (!this.stillCurrent(generation, key)) return;
        for (const turn of chunk) {
          this.batchRequested.add(turn);
          this.batchPending.delete(turn);
        }
        this.append(rows);
      } catch {
        if (this.generation === generation && this.key === key) {
          for (const turn of chunk) this.batchPending.delete(turn);
        }
      }
    });
    await Promise.all(tasks);
  }

  /**
   * Fetch one missing thinking row or tool call/result pair for a turn.
   * Call(i) and Result(i) share one request slot because both return the pair.
   */
  ensureFocus(turnInput: string, focus: DetailKind): Promise<void> {
    const { context, generation, key } = this.refresh();
    const turn = String(turnInput ?? "").trim();
    if (!context.session || !turn || !isDetailKind(focus)) {
      return Promise.resolve();
    }
    const slot = `${turn}\u0000${focusKey(focus)}`;
    if (this.focusRequested.has(slot)) return Promise.resolve();
    const pending = this.focusPending.get(slot);
    if (pending) return pending;
    const holder: { task?: Promise<void> } = {};
    const task: Promise<void> = (async () => {
      try {
        const rows = await this.fetchRows(context, [turn], focus);
        if (!this.stillCurrent(generation, key)) return;
        this.focusRequested.add(slot);
        this.append(rows);
      } catch {
        // Leave the slot unmarked so an explicit expand can retry.
      } finally {
        if (this.focusPending.get(slot) === holder.task) {
          this.focusPending.delete(slot);
        }
      }
    })();
    holder.task = task;
    this.focusPending.set(slot, task);
    return task;
  }
}
