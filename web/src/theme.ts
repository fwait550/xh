import { computed, ref } from "vue";

export type ThemeMode = "system" | "light" | "dark";

export interface ServerTheme {
  mode?: string;
  dark_theme?: string;
  light_theme?: string;
  dark_accent?: string;
  light_accent?: string;
}

const DEFAULT_ACCENTS: Record<string, string> = {
  "catppuccin-mocha": "#89b4fa",
  "catppuccin-macchiato": "#8aadf4",
  "catppuccin-frappe": "#8caaee",
  "catppuccin-latte": "#1e66f5",
  "classic-dark": "#2dd4bf",
  "classic-light": "#0f766e",
};

const ACCENT_PROPS = [
  "--accent",
  "--accent-solid",
  "--accent-solid-hover",
  "--accent-fg",
  "--soft",
  "--soft-strong",
] as const;

let serverConfig: ServerTheme | null = null;
const systemTick = ref(0);

function readSavedThemeRaw(): ThemeMode | null {
  if (typeof window === "undefined") return null;
  try {
    const saved = window.localStorage?.getItem("xhTheme");
    return saved === "light" || saved === "dark" || saved === "system"
      ? saved
      : null;
  } catch {
    return null;
  }
}

function readSavedTheme(): ThemeMode {
  return readSavedThemeRaw() ?? "system";
}

function systemPrefersDark(): boolean {
  if (typeof window === "undefined") return false;
  return Boolean(window.matchMedia?.("(prefers-color-scheme: dark)").matches);
}

if (typeof window !== "undefined") {
  const media = window.matchMedia?.("(prefers-color-scheme: dark)");
  media?.addEventListener?.("change", () => {
    systemTick.value += 1;
    if (theme.value === "system") applyTheme("system");
  });
}

export const theme = ref<ThemeMode>(readSavedTheme());

export const isDark = computed<boolean>(() => {
  void systemTick.value;
  if (theme.value === "dark") return true;
  if (theme.value === "light") return false;
  return systemPrefersDark();
});

function resolveFlavor(name: string | undefined, dark: boolean): string {
  const normalized = name?.toLowerCase();
  if (!normalized || normalized === "catppuccin") {
    return dark ? "catppuccin-mocha" : "catppuccin-latte";
  }
  if (normalized === "classic") {
    return dark ? "classic-dark" : "classic-light";
  }
  return normalized;
}

function isDarkFlavor(flavor: string): boolean {
  return flavor !== "catppuccin-latte" && flavor !== "classic-light";
}

function clearCustomAccent(root: HTMLElement): void {
  for (const prop of ACCENT_PROPS) {
    root.style?.removeProperty(prop);
  }
}

function applyCustomAccent(
  root: HTMLElement,
  hex: string,
  darkFlavor: boolean,
): void {
  if (!root.style) return;
  const r = parseInt(hex.slice(1, 3), 16);
  const g = parseInt(hex.slice(3, 5), 16);
  const b = parseInt(hex.slice(5, 7), 16);
  const brightness = 0.299 * r + 0.587 * g + 0.114 * b;
  const fg = brightness > 140 ? "#11111b" : "#eff1f5";
  const hover = `color-mix(in srgb, ${hex} 86%, ${darkFlavor ? "white" : "black"})`;
  root.style.setProperty("--accent", hex);
  root.style.setProperty("--accent-solid", hex);
  root.style.setProperty("--accent-solid-hover", hover);
  root.style.setProperty("--accent-fg", fg);
  root.style.setProperty(
    "--soft",
    `rgba(${r}, ${g}, ${b}, ${darkFlavor ? 0.12 : 0.1})`,
  );
  root.style.setProperty(
    "--soft-strong",
    `rgba(${r}, ${g}, ${b}, ${darkFlavor ? 0.22 : 0.18})`,
  );
}

export function applyTheme(mode: ThemeMode = theme.value): void {
  if (typeof document === "undefined") return;
  const root = document.documentElement;
  if (mode === "light" || mode === "dark") {
    root.dataset.theme = mode;
  } else {
    delete root.dataset.theme;
  }
  if (!serverConfig) {
    delete root.dataset.flavor;
    clearCustomAccent(root);
    return;
  }
  const dark =
    mode === "dark" ? true : mode === "light" ? false : systemPrefersDark();
  const flavor = resolveFlavor(
    dark ? serverConfig.dark_theme : serverConfig.light_theme,
    dark,
  );
  root.dataset.flavor = flavor;
  const accent = (
    dark ? serverConfig.dark_accent : serverConfig.light_accent
  )?.toLowerCase();
  if (
    accent &&
    /^#[0-9a-f]{6}$/.test(accent) &&
    accent !== DEFAULT_ACCENTS[flavor]
  ) {
    applyCustomAccent(root, accent, isDarkFlavor(flavor));
  } else {
    clearCustomAccent(root);
  }
}

export function applyServerTheme(serverTheme?: ServerTheme): void {
  serverConfig = serverTheme ?? null;
  if (serverConfig?.mode && readSavedThemeRaw() === null) {
    const mode = serverConfig.mode.toLowerCase();
    theme.value =
      mode === "dark" ? "dark" : mode === "light" ? "light" : "system";
  }
  applyTheme(theme.value);
}

export function toggleTheme(): void {
  const next: ThemeMode = isDark.value ? "light" : "dark";
  theme.value = next;
  if (typeof window !== "undefined") {
    try {
      window.localStorage?.setItem("xhTheme", next);
    } catch {
      // Ignore storage quota or privacy-mode restrictions.
    }
  }
  applyTheme(next);
}
