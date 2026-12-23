import { afterEach, expect, it } from "vitest";
import { applyTheme, isDark, theme, toggleTheme } from "./theme";

const initial = theme.value;

afterEach(() => {
  theme.value = initial;
  delete (globalThis as any).document;
});

it("toggles between light and dark themes and updates root dataset", () => {
  const dataset: Record<string, string> = {};
  (globalThis as any).document = { documentElement: { dataset } };

  theme.value = "light";
  applyTheme();
  expect(isDark.value).toBe(false);
  expect(dataset.theme).toBe("light");

  toggleTheme();
  expect(theme.value).toBe("dark");
  expect(isDark.value).toBe(true);
  expect(dataset.theme).toBe("dark");

  toggleTheme();
  expect(theme.value).toBe("light");
  expect(isDark.value).toBe(false);
  expect(dataset.theme).toBe("light");

  applyTheme("system");
  expect(dataset.theme).toBeUndefined();
});
