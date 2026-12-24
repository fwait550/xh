import { t, label as translate } from "../i18n";

export function errorMessage(error: unknown, fallback: string): string {
  if (error && typeof error === "object" && "message" in error) {
    const message = (error as { message?: unknown }).message;
    if (typeof message === "string" && message.trim()) return message;
  }
  if (typeof error === "string" && error.trim()) return error;
  return fallback;
}

export function checkReply(reply: any, fallback: string): any {
  if (reply && reply.type === "error") {
    throw new Error(reply.message || fallback);
  }
  return reply;
}

const numberFormat = new Intl.NumberFormat("en-US");

export function fmtNum(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  return numberFormat.format(value);
}

export function fmtTokens(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  if (value >= 1_000_000)
    return `${(value / 1_000_000).toFixed(value >= 10_000_000 ? 0 : 1)}M`;
  if (value >= 1_000)
    return `${(value / 1_000).toFixed(value >= 100_000 ? 0 : 1)}k`;
  return String(value);
}

export function fmtBytes(value: number | null | undefined): string {
  if (value == null || !Number.isFinite(value)) return "—";
  if (value >= 1_073_741_824) return `${(value / 1_073_741_824).toFixed(1)} GB`;
  if (value >= 1_048_576) return `${(value / 1_048_576).toFixed(1)} MB`;
  if (value >= 1024) return `${(value / 1024).toFixed(1)} KB`;
  return `${Math.round(value)} B`;
}

export function fmtDuration(ms: number | null | undefined): string {
  if (ms == null || !Number.isFinite(ms)) return "—";
  const value = Math.max(0, ms);
  if (value < 1000) return `${Math.round(value)}ms`;
  if (value < 60_000)
    return `${(value / 1000).toFixed(value < 10_000 ? 1 : 0)}s`;
  if (value < 3_600_000) {
    const minutes = Math.floor(value / 60_000);
    const seconds = Math.floor((value % 60_000) / 1000);
    return `${minutes}m ${seconds}s`;
  }
  const hours = Math.floor(value / 3_600_000);
  const minutes = Math.floor((value % 3_600_000) / 60_000);
  return `${hours}h ${minutes}m`;
}

export function fmtAgo(
  ms: number | null | undefined,
  nowMs: number = Date.now(),
): string {
  if (ms == null || !Number.isFinite(ms)) return "";
  const delta = Math.max(0, nowMs - ms);
  if (delta < 1500) return t("just now");
  return t("{time} ago", { time: fmtDuration(delta) });
}

export function titleCase(value: string): string {
  return translate(
    value.replace(/[_-]+/g, " ").replace(/\b\w/g, (c) => c.toUpperCase()),
  );
}

export function fileBase(path: string): string {
  const index = path.lastIndexOf("/");
  return index >= 0 ? path.slice(index + 1) : path;
}

export function fileDir(path: string): string {
  const index = path.lastIndexOf("/");
  return index > 0 ? path.slice(0, index) : "";
}

export function diffSign(kind: string): string {
  if (kind === "added") return "+";
  if (kind === "removed") return "−";
  return " ";
}

export interface WriteChange {
  path: string;
  created: boolean;
  lines: number;
  bytes: number;
  diff: any | null;
  text: string;
  count: number;
}

export function collectWrites(rows: any[]): Omit<WriteChange, "count">[] {
  const writes: Omit<WriteChange, "count">[] = [];
  const visit = (preview: any, text: string) => {
    if (!preview) return;
    if (Array.isArray(preview)) {
      for (const item of preview) visit(item, text);
      return;
    }
    if (typeof preview === "string") return;
    if (preview.write && typeof preview.write === "object") {
      const write = preview.write;
      writes.push({
        path: String(write.path ?? ""),
        created: !!write.created,
        lines: Number(write.lines ?? 0),
        bytes: Number(write.bytes ?? 0),
        diff: write.diff ?? null,
        text,
      });
      return;
    }
    if (preview.batch && Array.isArray(preview.batch.files)) {
      for (const file of preview.batch.files) visit(file, text);
    }
  };
  for (const row of rows) {
    visit(row?.preview, typeof row?.text === "string" ? row.text : "");
  }
  return writes;
}

export function aggregateWrites(rows: any[]): WriteChange[] {
  const map = new Map<string, WriteChange>();
  for (const write of collectWrites(rows)) {
    if (!write.path) continue;
    const previous = map.get(write.path);
    if (previous) map.delete(write.path);
    map.set(write.path, {
      ...write,
      count: (previous?.count ?? 0) + 1,
    });
  }
  return Array.from(map.values()).reverse();
}
