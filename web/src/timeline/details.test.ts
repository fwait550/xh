import { afterEach, describe, expect, it } from "vitest";
import { locale } from "../i18n";
import {
  escapeHtml,
  markdownCache,
  md,
  promptCache,
  renderMarkdown,
  renderPrompt,
} from "./markdown";
import {
  diffBlock,
  diffLineKind,
  diffLineSign,
  diffLineText,
  errorText,
  formatDuration,
  hunkLabel,
  indexDetails,
  mergeDetail,
  normalizeDetail,
  parseDetailKind,
  previewBlocks,
  previewObject,
  previewSearchText,
  toolSummary,
} from "./details";

const initialLocale = locale.value;

afterEach(() => {
  locale.value = initialLocale;
  markdownCache.clear();
  promptCache.clear();
});

describe("indexDetails", () => {
  it("merges copies and fragments without changing the visible events", () => {
    const turns = indexDetails(
      [
        { turn: "a", kind: { Call: 0 }, text: "read" },
        { turn: "b", kind: { Call: 0 }, text: "write" },
        { turn: "a", kind: { Result: 0 }, id: "one", text: "short" },
      ],
      [
        { turn: "a", kind: { Call: 0 }, elapsed_ms: 17 },
        { turn: "a", kind: { Result: 0 }, id: "one", text: "longer" },
      ],
      [{ turn: "a", kind: { Result: 0 }, id: "two", elapsed_ms: 9 }],
    );
    const a = turns.get("a")!;
    expect(a.rows.map((row) => row.rawId)).toEqual(["", "one", "two"]);
    expect(a.tools.get(0)?.call).toMatchObject({
      inputText: "read",
      durationMs: 17,
    });
    expect(a.tools.get(0)?.result).toMatchObject({
      outputText: "longer",
      durationMs: 9,
    });
    expect(a.rows[1].durationMs).toBeUndefined();
    expect(turns.get("b")?.tools.get(0)?.call?.inputText).toBe("write");
    expect(turns.get("b")?.tools.get(0)?.result).toBeUndefined();
  });

  it("keeps thought order and joins streaming fragments at the same position", () => {
    const rows = [3, 1, 1].map((seq, i) => ({
      turn: "t",
      kind: "Thinking",
      at: { seq },
      text: String(i),
    }));
    const turn = indexDetails(rows, [{ kind: "unknown", turn: "t" }]).get("t")!;
    expect(turn.thoughts.map((row) => row.thinking)).toEqual(["0", "12"]);
    expect(turn.rows).toEqual(turn.thoughts);
  });
});

describe("timeline/markdown", () => {
  it("sanitizes unsafe links and hardens safe links", () => {
    expect(md.validateLink("https://example.com/docs")).toBe(true);
    expect(md.validateLink("http://localhost:3000")).toBe(true);
    expect(md.validateLink("mailto:dev@example.com")).toBe(true);
    expect(md.validateLink("tel:+123456")).toBe(true);
    expect(md.validateLink("/relative/path")).toBe(true);

    expect(md.validateLink("")).toBe(false);
    expect(md.validateLink("//evil.example/a")).toBe(false);
    expect(md.validateLink("javascript:alert(1)")).toBe(false);
    expect(md.validateLink("vbscript:msgbox(1)")).toBe(false);
    expect(md.validateLink("file:///etc/passwd")).toBe(false);
    expect(md.validateLink("blob:https://example.com/1")).toBe(false);
    expect(md.validateLink("data:text/html,<script>alert(1)</script>")).toBe(
      false,
    );

    const safe = renderMarkdown("[docs](https://example.com)");
    expect(safe).toContain('href="https://example.com"');
    expect(safe).toContain('target="_blank"');
    expect(safe).toContain('rel="noopener noreferrer nofollow"');

    const unsafe = renderMarkdown("[click](javascript:alert(1))");
    expect(unsafe).not.toContain("<a ");
    expect(unsafe).not.toContain("href=");

    const rawHtml = renderMarkdown('<script>alert("x")</script>');
    expect(rawHtml).not.toContain("<script>");
    expect(rawHtml).toContain("&lt;script&gt;");
  });

  it("blocks remote markdown images and escapes alt text", () => {
    locale.value = "en";
    const withAlt = renderMarkdown("![logo <img src=x>](https://a.test/i.png)");
    expect(withAlt).not.toContain("<img");
    expect(withAlt).toContain('class="blocked-image"');
    expect(withAlt).toContain(
      'aria-label="Image blocked: logo &lt;img src=x&gt;"',
    );

    markdownCache.clear();
    const noAlt = renderMarkdown("![](https://a.test/i.png)");
    expect(noAlt).toContain('aria-label="Image blocked"');
    expect(escapeHtml(`a&b<c>"d'e`)).toBe("a&amp;b&lt;c&gt;&quot;d&#39;e");
  });

  it("renders [Image #N] tokens as chips inside prompt markdown", () => {
    locale.value = "en";
    const html = renderPrompt({
      prompt: "Check **this** [Image #1] and [Image #2]",
    });
    expect(html).toContain("<strong>this</strong>");
    expect(html).toContain('<span class="image-chip">Image #1</span>');
    expect(html).toContain('<span class="image-chip">Image #2</span>');
    expect(promptCache.size).toBe(1);

    promptCache.clear();
    locale.value = "zh-CN";
    const zhHtml = renderPrompt({ prompt: "请看 [Image #3]" });
    expect(zhHtml).toContain('<span class="image-chip">图片 #3</span>');
  });
});

describe("timeline/details", () => {
  it("parses string and object detail kinds", () => {
    expect(parseDetailKind("Thinking")).toEqual({ type: "thinking" });
    expect(parseDetailKind("call_2")).toEqual({ type: "call", index: 2 });
    expect(parseDetailKind({ Call: 4 })).toEqual({ type: "call", index: 4 });
    expect(parseDetailKind({ Result: "7" })).toEqual({
      type: "result",
      index: 7,
    });
    expect(parseDetailKind({ type: "thinking" })).toEqual({ type: "thinking" });
    expect(parseDetailKind("unknown")).toEqual({ type: "other" });
  });

  it("normalizes and merges incremental details cleanly", () => {
    const call = normalizeDetail(
      {
        id: "d1",
        turn: 12,
        kind: { Call: 0 },
        text: '{"command":"git status"}',
        tool: "shell",
        started_ms: 1000,
      },
      "fallback",
    );
    expect(call.key).toBe("id:d1");
    expect(call.turn).toBe("12");
    expect(call.type).toBe("call");
    expect(call.index).toBe(0);
    expect(call.inputText).toBe('{\n  "command": "git status"\n}');
    expect(toolSummary(call)).toBe("git status");

    const thinkA = normalizeDetail(
      {
        turn: "t1",
        kind: "Thinking",
        text: "Step 1",
        at: { offset: 1, seq: 2 },
      },
      "fb1",
    );
    const thinkB = normalizeDetail(
      {
        turn: "t1",
        kind: "Thinking",
        text: "Step 1 -> Step 2",
        duration_ms: 420,
        at: { offset: 1, seq: 2 },
      },
      "fb2",
    );
    expect(thinkA.key).toBe("t1:thinking:1:2");
    mergeDetail(thinkA, thinkB);
    expect(thinkA.thinking).toBe("Step 1 -> Step 2");
    expect(thinkA.durationMs).toBe(420);

    const thinkChunk = normalizeDetail(
      { turn: "t1", kind: "Thinking", text: " -> Step 3" },
      "fb3",
    );
    mergeDetail(thinkA, thinkChunk);
    expect(thinkA.thinking).toBe("Step 1 -> Step 2 -> Step 3");
  });

  it("parses write, batch, search, image, and skill preview blocks", () => {
    locale.value = "en";
    expect(previewObject("directory")).toEqual({
      kind: "directory",
      data: null,
    });

    const writePreview = {
      write: {
        path: "src/app.ts",
        diff: {
          added: 2,
          removed: 1,
          hunks: [
            {
              old_start: 10,
              old_count: 2,
              new_start: 10,
              new_count: 3,
              lines: [
                { kind: "removed", old_line: 10, text: "old" },
                { kind: "added", new_line: 10, text: "new" },
                { kind: "context", old_line: 11, new_line: 11, text: "same" },
              ],
            },
          ],
        },
      },
    };
    const blocks = previewBlocks(writePreview);
    expect(blocks).toHaveLength(1);
    expect(blocks[0]).toMatchObject({
      kind: "diff",
      path: "src/app.ts",
      added: 2,
      removed: 1,
      truncated: false,
    });
    expect(hunkLabel(blocks[0].hunks![0])).toBe("@@ -10,2 +10,3 @@");
    expect(diffLineKind(blocks[0].hunks![0].lines[0])).toBe("removed");
    expect(diffLineSign(blocks[0].hunks![0].lines[0])).toBe("-");
    expect(diffLineSign(blocks[0].hunks![0].lines[1])).toBe("+");
    expect(diffLineText(blocks[0].hunks![0].lines[2])).toBe("same");

    expect(diffBlock({ path: "new.ts", created: true }).note).toBe("New file");
    expect(diffBlock({ path: "big.ts", truncated: true }).note).toBe(
      "Diff preview truncated",
    );
    expect(diffBlock({ path: "empty.ts" }).note).toBe("No diff hunks");

    const batchBlocks = previewBlocks({
      batch: {
        files: [
          { write: { path: "a.ts", created: true } },
          { write: { path: "b.ts", diff: { added: 1, removed: 0 } } },
        ],
      },
    });
    expect(batchBlocks.map((b) => b.path)).toEqual(["a.ts", "b.ts"]);

    expect(
      previewBlocks({ search: { files: 1, lines: 5, truncated: true } }),
    ).toEqual([{ kind: "text", text: "1 file · 5 lines · truncated" }]);
    expect(
      previewBlocks({ image: { mime: "image/png", bytes: 2048 } }),
    ).toEqual([{ kind: "text", text: "image/png · 2048 bytes" }]);
    expect(previewBlocks({ skill: { description: "Run checks" } })).toEqual([
      { kind: "text", text: "Run checks" },
    ]);
    expect(previewBlocks({ background: {} })).toEqual([]);
  });

  it("formats durations, search previews, and errors", () => {
    expect(formatDuration(undefined)).toBe("");
    expect(formatDuration(450)).toBe("450ms");
    expect(formatDuration(2000)).toBe("2s");
    expect(formatDuration(2350)).toBe("2.4s");
    expect(formatDuration(65000)).toBe("1m 05s");
    expect(formatDuration(3_720_000)).toBe("1h 02m");

    expect(
      toolSummary(
        normalizeDetail(
          { kind: { Call: 0 }, input: { pattern: "TODO" } },
          "k1",
        ),
      ),
    ).toBe("TODO");
    expect(
      toolSummary(
        normalizeDetail(
          { kind: { Call: 0 }, input: { path: "web/src", pattern: "TODO" } },
          "k2",
        ),
      ),
    ).toBe("web/src");

    expect(previewSearchText({ path: "README.md" })).toBe(
      '{"path":"README.md"}',
    );
    expect(errorText(new Error("boom"), "fallback")).toBe("boom");
    expect(errorText("   ", "fallback")).toBe("fallback");
  });
});
