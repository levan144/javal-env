// Light, dark or follow the system. Kept in the page's own storage: it is a
// preference of this window, not daemon state.

export type Theme = "system" | "light" | "dark";

const KEY = "javal-env.theme";

export function savedTheme(): Theme {
  const t = globalThis.localStorage?.getItem(KEY);
  return t === "light" || t === "dark" ? t : "system";
}

/** Apply `theme` to the page and remember it. */
export function setTheme(theme: Theme): void {
  if (theme === "system") {
    globalThis.localStorage?.removeItem(KEY);
    delete document.documentElement.dataset.theme;
  } else {
    globalThis.localStorage?.setItem(KEY, theme);
    document.documentElement.dataset.theme = theme;
  }
}
