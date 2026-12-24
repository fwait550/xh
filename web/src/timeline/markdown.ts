import MarkdownIt from "markdown-it";
import { t } from "../i18n";

export const md = new MarkdownIt({
  html: false,
  linkify: true,
  breaks: true,
  typographer: false,
});

export function escapeHtml(value: string): string {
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

export const markdownCache = new Map<string, string>();
export const promptCache = new Map<string, string>();

function remember(
  cache: Map<string, string>,
  key: string,
  value: string,
): string {
  if (cache.size > 240) cache.clear();
  cache.set(key, value);
  return value;
}

export function renderMarkdown(value: unknown): string {
  const source = typeof value === "string" ? value : String(value ?? "");
  if (source.length <= 20000) {
    const cached = markdownCache.get(source);
    if (cached !== undefined) return cached;
  }
  const html = md.render(source);
  if (source.length <= 20000) remember(markdownCache, source, html);
  return html;
}

export function renderPrompt(turn: any): string {
  const raw = typeof turn?.prompt === "string" ? turn.prompt : "";
  const agent = typeof turn?.agent === "string" && turn.agent ? turn.agent : "";
  const source = agent ? `@${agent} · ${raw}` : raw;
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
