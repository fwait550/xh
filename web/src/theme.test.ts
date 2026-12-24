import { afterEach, expect, it } from "vitest";
import {
  applyServerTheme,
  applyTheme,
  isDark,
  theme,
  toggleTheme,
} from "./theme";

const initial = theme.value;

function mockRoot() {
  const dataset: Record<string, string> = {};
  const styles = new Map<string, string>();
  (globalThis as any).document = {
    documentElement: {
      dataset,
      style: {
        setProperty: (k: string, v: string) => styles.set(k, v),
        removeProperty: (k: string) => styles.delete(k),
      },
    },
  };
  return { dataset, styles };
}

afterEach(() => {
  applyServerTheme(undefined);
  theme.value = initial;
  delete (globalThis as any).document;
  delete (globalThis as any).window;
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

it("applies server mode, flavor, and custom accent overrides", () => {
  const { dataset, styles } = mockRoot();
  const storage = new Map<string, string>();
  (globalThis as any).window = {
    localStorage: {
      getItem: (k: string) => storage.get(k) ?? null,
      setItem: (k: string, v: string) => storage.set(k, v),
    },
    matchMedia: () => ({ matches: false }),
  };

  applyServerTheme({
    mode: "dark",
    dark_theme: "catppuccin-macchiato",
    light_theme: "catppuccin-latte",
    dark_accent: "#c6a0f6",
    light_accent: "#1e66f5",
  });

  expect(theme.value).toBe("dark");
  expect(dataset.theme).toBe("dark");
  expect(dataset.flavor).toBe("catppuccin-macchiato");
  expect(styles.get("--accent")).toBe("#c6a0f6");
  expect(styles.get("--accent-solid")).toBe("#c6a0f6");
  expect(styles.get("--accent-fg")).toBe("#11111b");
  expect(styles.get("--soft")).toBe("rgba(198, 160, 246, 0.12)");

  toggleTheme();
  expect(theme.value).toBe("light");
  expect(dataset.theme).toBe("light");
  expect(dataset.flavor).toBe("catppuccin-latte");
  expect(styles.has("--accent")).toBe(false);
  expect(storage.get("xhTheme")).toBe("light");

  applyServerTheme({
    mode: "dark",
    dark_theme: "classic",
    light_theme: "classic",
    dark_accent: "#2dd4bf",
    light_accent: "#0f766e",
  });
  expect(theme.value).toBe("light");
  expect(dataset.flavor).toBe("classic-light");
  expect(styles.has("--accent")).toBe(false);

  toggleTheme();
  expect(dataset.flavor).toBe("classic-dark");
  expect(styles.has("--accent")).toBe(false);
});
