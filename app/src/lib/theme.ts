// Dark, light or follow the system. Kept in the page's own storage: it is a
// preference of this window, not daemon state.

export type Theme = "system" | "light" | "dark";

const KEY = "javal-env.theme";

export function savedTheme(): Theme {
  const t = globalThis.localStorage?.getItem(KEY);
  return t === "light" || t === "system" ? t : "dark";
}

/** Apply `theme` to the page and remember it. */
export function setTheme(theme: Theme): void {
  globalThis.localStorage?.setItem(KEY, theme);
  document.documentElement.dataset.theme = theme;
}
