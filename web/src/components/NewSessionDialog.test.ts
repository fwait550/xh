import { createSSRApp, h } from "vue";
import { renderToString } from "vue/server-renderer";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import NewSessionDialog, {
  buildProviderOptions,
  canSubmitNewSession,
  createSessionRequest,
  mergeProviderNames,
} from "./NewSessionDialog.vue";
import { locale } from "../i18n";

const initialLocale = locale.value;

beforeEach(() => {
  locale.value = "en";
});

afterEach(() => {
  locale.value = initialLocale;
});

describe("NewSessionDialog provider options", () => {
  it("deduplicates providers with known providers taking priority", () => {
    expect(
      mergeProviderNames(
        ["anthropic", "", "openai", "anthropic"],
        ["openai", "google", "", "google"],
      ),
    ).toEqual(["anthropic", "openai", "google"]);
    expect(mergeProviderNames([], ["anthropic", "openai"])).toEqual([
      "anthropic",
      "openai",
    ]);
    expect(mergeProviderNames(undefined, undefined)).toEqual([]);
  });

  it("keeps the selected provider even when it is missing from the list", () => {
    expect(
      buildProviderOptions(
        ["anthropic", "openai"],
        "anthropic",
        "Default provider",
      ),
    ).toEqual([
      { value: "", label: "Default provider" },
      { value: "anthropic", label: "anthropic" },
      { value: "openai", label: "openai" },
    ]);
    expect(
      buildProviderOptions(["anthropic"], "codex", "Default provider"),
    ).toEqual([
      { value: "", label: "Default provider" },
      { value: "codex", label: "codex" },
      { value: "anthropic", label: "anthropic" },
    ]);
    expect(buildProviderOptions([], "", "Default provider")).toEqual([
      { value: "", label: "Default provider" },
    ]);
  });
});

describe("NewSessionDialog submission boundaries", () => {
  it("only allows submission with a non-empty directory outside busy states", () => {
    expect(canSubmitNewSession("/tmp/project", false, false)).toBe(true);
    expect(canSubmitNewSession("  /tmp/project  ", false, false)).toBe(true);
    expect(canSubmitNewSession("", false, false)).toBe(false);
    expect(canSubmitNewSession("   ", false, false)).toBe(false);
    expect(canSubmitNewSession("/tmp/project", true, false)).toBe(false);
    expect(canSubmitNewSession("/tmp/project", false, true)).toBe(false);
  });

  it("builds the create request with the existing directory and optional provider", () => {
    expect(createSessionRequest("/tmp/project ", "full", "")).toEqual({
      op: "create",
      directory: "/tmp/project ",
      mode: "full",
    });
    expect(createSessionRequest("/tmp/project", "read", "anthropic")).toEqual({
      op: "create",
      directory: "/tmp/project",
      mode: "read",
      provider: "anthropic",
    });
  });

  it("renders with Full access and the initial directory and provider", async () => {
    const app = createSSRApp({
      render: () =>
        h(NewSessionDialog, {
          projects: [],
          initialDirectory: "/tmp/project",
          initialProvider: "codex",
          knownProviders: ["anthropic"],
          availableProviders: ["codex", "anthropic"],
        }),
    });
    const html = await renderToString(app);
    expect(html).toContain("Full access includes running shell commands.");
    expect(html).toContain('value="/tmp/project"');
    expect(html).toContain("codex");
  });
});
