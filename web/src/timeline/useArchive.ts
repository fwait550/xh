import { computed, reactive, type ComputedRef } from "vue";
import {
  arrayOf,
  finiteNumber,
  imageEntryIndex,
  itemImage,
  parseDetailKind,
} from "./details";

export interface ArchiveState {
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

export interface TimelineArchiveOptions {
  sessionId: ComputedRef<string>;
  turns: ComputedRef<any[]>;
  observing: ComputedRef<boolean>;
}

export function useTimelineArchive(options: TimelineArchiveOptions) {
  const { sessionId, turns, observing } = options;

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
  const imageUrlCache = new Map<string, string>();

  function ensureArchiveForSession() {
    const sid = sessionId.value;
    if (!sid) return;
    if (archive.session === sid && archive.loaded) return;
    void loadArchive();
  }

  async function loadArchive(force = false): Promise<void> {
    if (observing.value) return;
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

  async function loadToolArchive(
    turnId: unknown,
    index: unknown,
    getNeed: (
      id: string,
      step: number,
    ) => { needCall: boolean; needResult: boolean },
  ): Promise<void> {
    if (!archive.loaded) await loadArchive();
    if (!archive.enabled) return;
    const id = String(turnId ?? "");
    const step = Number(index ?? 0);
    const { needCall, needResult } = getNeed(id, step);
    const requests: Promise<any>[] = [];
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

  function resetArchive() {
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
  }

  function disposeArchive() {
    archiveSeq++;
    pendingItems.clear();
  }

  return {
    archive,
    ensureArchiveForSession,
    loadArchive,
    imageSrc,
    imagesFor,
    ensureImagesForTurns,
    ensureImagesForTurn,
    resolvedImagesForTurn,
    loadToolArchive,
    resetArchive,
    disposeArchive,
  };
}
