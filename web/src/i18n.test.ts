import { expect, it, afterEach } from "vitest";
import { locale, label, preferredLocale, t } from "./i18n";

const initial = locale.value;
afterEach(() => {
  locale.value = initial;
});

it("uses the browser language until the device chooses a supported language", () => {
  expect(preferredLocale(null, "zh-Hans-CN")).toBe("zh-CN");
  expect(preferredLocale(null, "zh")).toBe("zh-CN");
  expect(preferredLocale("en", "zh-CN")).toBe("en");
  expect(preferredLocale("zh-CN", "en-US")).toBe("zh-CN");
  expect(preferredLocale("invalid", "fr")).toBe("en");
});

it("updates messages in place and preserves names and unknown diagnostics", () => {
  locale.value = "zh-CN";
  expect(t("Full")).toBe("完全访问");
  expect(t("Thinking")).toBe("思考");
  expect(t("Append draft from {name}", { name: "$& {name}" })).toBe(
    "追加来自 $& {name} 的草稿",
  );
  expect(label("toString")).toBe("toString");
  expect(label("custom message")).toBe("custom message");
  locale.value = "en";
  expect(t("Full")).toBe("Full");
  expect(t("{count} active", { count: 2 })).toBe("2 active");
});
