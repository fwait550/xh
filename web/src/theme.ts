import { computed, ref } from "vue";

export type ThemeMode = "system" | "light" | "dark";

function readSavedTheme(): ThemeMode {
  if (typeof window === "undefined") return "system";
  try {
    const saved = window.localStorage?.getItem("xhTheme");
    return saved === "light" || saved === "dark" || saved === "system"
      ? saved
      : "system";
  } catch {
    return "system";
  }
}

export const theme = ref<ThemeMode>(readSavedTheme());

export const isDark = computed<boolean>(() => {
  if (theme.value === "dark") return true;
  if (theme.value === "light") return false;
  if (typeof window === "undefined") return false;
  return Boolean(window.matchMedia?.("(prefers-color-scheme: dark)").matches);
});

export function applyTheme(mode: ThemeMode = theme.value): void {
  if (typeof document === "undefined") return;
  const root = document.documentElement;
  if (mode === "light" || mode === "dark") {
    root.dataset.theme = mode;
  } else {
    delete root.dataset.theme;
  }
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
