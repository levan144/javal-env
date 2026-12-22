// Small rules for site forms, the same the daemon applies, so a mistake
// shows while typing.

import type { PathRoute } from "./types";

const NAME = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;

/** Site names the daemon accepts: lowercase letters, digits and `-`. */
export function isSiteName(name: string): boolean {
  return NAME.test(name);
}

/** A site name from a folder such as `C:\www\My Shop\public`, or "". */
export function nameFromFolder(folder: string): string {
  const parts = folder.split(/[\\/]/).filter(Boolean);
  // Frameworks serve a subfolder; the project is the one above.
  const generic = ["public", "web", "htdocs", "public_html", "www", "dist"];
  while (parts.length > 1 && generic.includes(parts[parts.length - 1]!.toLowerCase())) parts.pop();
  const guess = (parts[parts.length - 1] ?? "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");
  return isSiteName(guess) ? guess : "";
}

/** A TCP port the user typed, or null. */
export function parsePort(text: string): number | null {
  const n = Number(text.trim());
  return Number.isInteger(n) && n > 0 && n < 65536 ? n : null;
}

/** `routes` with the rule for `path` set to `port`; `/x` and `/x/` are the same path. */
export function withRoute(routes: PathRoute[], path: string, port: number): PathRoute[] {
  const key = (p: string) => p.replace(/\/+$/, "");
  return [...routes.filter((r) => key(r.path) !== key(path)), { path, port }];
}

/** Installed versions as the minors sites ask for (`8.3`), newest first. */
export function minors(versions: string[]): string[] {
  const all = new Set(versions.map((v) => v.split(".").slice(0, 2).join(".")));
  return [...all].sort((a, b) => b.localeCompare(a, undefined, { numeric: true }));
}
