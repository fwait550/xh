import { afterEach, describe, expect, it } from "vitest";
import { locale } from "../i18n";
import {
  aggregateWrites,
  checkReply,
  collectWrites,
  diffSign,
  errorMessage,
  fileBase,
  fileDir,
  fmtAgo,
  fmtBytes,
  fmtDuration,
  fmtNum,
  fmtTokens,
  titleCase,
} from "./format";

const initialLocale = locale.value;

afterEach(() => {
  locale.value = initialLocale;
});

describe("inspector/format", () => {
  it("extracts error messages and checks rpc replies", () => {
    expect(errorMessage(new Error("Request failed"), "fallback")).toBe(
      "Request failed",
    );
    expect(errorMessage({ message: "Denied" }, "fallback")).toBe("Denied");
    expect(errorMessage("Plain text", "fallback")).toBe("Plain text");
    expect(errorMessage("   ", "fallback")).toBe("fallback");
    expect(errorMessage(null, "fallback")).toBe("fallback");

    expect(checkReply({ type: "ok", value: 1 }, "err")).toEqual({
      type: "ok",
      value: 1,
    });
    expect(() =>
      checkReply({ type: "error", message: "Bad session" }, "fallback"),
    ).toThrow("Bad session");
    expect(() => checkReply({ type: "error" }, "fallback")).toThrow("fallback");
  });

  it("formats numbers, tokens, bytes, durations, and relative times", () => {
    locale.value = "en";
    expect(fmtNum(null)).toBe("—");
    expect(fmtNum(Number.NaN)).toBe("—");
    expect(fmtNum(12345)).toBe("12,345");

    expect(fmtTokens(undefined)).toBe("—");
    expect(fmtTokens(950)).toBe("950");
    expect(fmtTokens(12_500)).toBe("12.5k");
    expect(fmtTokens(150_000)).toBe("150k");
    expect(fmtTokens(2_400_000)).toBe("2.4M");
    expect(fmtTokens(12_000_000)).toBe("12M");

    expect(fmtBytes(null)).toBe("—");
    expect(fmtBytes(512)).toBe("512 B");
    expect(fmtBytes(2048)).toBe("2.0 KB");
    expect(fmtBytes(5 * 1024 * 1024)).toBe("5.0 MB");
    expect(fmtBytes(2 * 1024 * 1024 * 1024)).toBe("2.0 GB");

    expect(fmtDuration(null)).toBe("—");
    expect(fmtDuration(250)).toBe("250ms");
    expect(fmtDuration(2400)).toBe("2.4s");
    expect(fmtDuration(15000)).toBe("15s");
    expect(fmtDuration(125_000)).toBe("2m 5s");
    expect(fmtDuration(3_720_000)).toBe("1h 2m");

    expect(fmtAgo(null, 10_000)).toBe("");
    expect(fmtAgo(9_500, 10_000)).toBe("just now");
    expect(fmtAgo(5_000, 10_000)).toBe("5.0s ago");
  });

  it("formats titles, file paths, and diff signs", () => {
    locale.value = "en";
    expect(titleCase("waiting_for-approval")).toBe("Waiting For Approval");
    expect(fileBase("web/src/Inspector.vue")).toBe("Inspector.vue");
    expect(fileBase("README.md")).toBe("README.md");
    expect(fileDir("web/src/Inspector.vue")).toBe("web/src");
    expect(fileDir("README.md")).toBe("");
    expect(fileDir("/root.txt")).toBe("");
    expect(diffSign("added")).toBe("+");
    expect(diffSign("removed")).toBe("−");
    expect(diffSign("context")).toBe(" ");
  });

  it("collects and aggregates file writes across single and batch previews", () => {
    const rows = [
      {
        text: "first write",
        preview: {
          write: {
            path: "src/a.ts",
            created: true,
            lines: 10,
            bytes: 200,
            diff: { added: 10, removed: 0 },
          },
        },
      },
      {
        text: "batch update",
        preview: {
          batch: {
            files: [
              {
                write: {
                  path: "src/b.ts",
                  created: false,
                  lines: 20,
                  bytes: 400,
                  diff: { added: 3, removed: 1 },
                },
              },
              {
                write: {
                  path: "src/a.ts",
                  created: false,
                  lines: 14,
                  bytes: 280,
                  diff: { added: 4, removed: 0 },
                },
              },
              {
                write: {
                  path: "",
                  lines: 1,
                  bytes: 10,
                },
              },
            ],
          },
        },
      },
      { text: "ignored", preview: "directory" },
    ];

    const raw = collectWrites(rows);
    expect(raw).toHaveLength(4);
    expect(raw.map((item) => item.path)).toEqual([
      "src/a.ts",
      "src/b.ts",
      "src/a.ts",
      "",
    ]);

    const aggregated = aggregateWrites(rows);
    expect(aggregated).toHaveLength(2);
    // Most recently updated file comes first, with deduplicated count
    expect(aggregated[0]).toMatchObject({
      path: "src/a.ts",
      count: 2,
      lines: 14,
      bytes: 280,
      text: "batch update",
    });
    expect(aggregated[1]).toMatchObject({
      path: "src/b.ts",
      count: 1,
      lines: 20,
      bytes: 400,
    });
  });
});
