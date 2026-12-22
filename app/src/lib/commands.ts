// What Ctrl+K can do: the list, built from what the app knows, and the
// search over it. Commands are data; the palette component runs them.

import { serviceLabel } from "./format";
import type { Model } from "./model";
import { href, NEW } from "./route";
import { isLive, isPool, shownServices, toStart, toStop } from "./services";

export type Run =
  | { kind: "go"; href: string }
  | { kind: "open"; url: string }
  | { kind: "service"; action: "start" | "stop" | "restart"; name: string }
  | { kind: "all"; action: "start" | "stop" };

export interface Command {
  id: string;
  label: string;
  /** What it is, shown at the right. */
  hint: string;
  /** More words that find it. */
  words?: string;
  run: Run;
}

export function commands(m: Model): Command[] {
  const list: Command[] = [];
  const page = (label: string, to: string, words = "") =>
    list.push({ id: `go:${to}`, label, hint: "Page", words, run: { kind: "go", href: to } });

  if (m.connected) {
    for (const s of m.sites) {
      list.push({
        id: `open:${s.name}`,
        label: `Open ${s.domain}`,
        hint: "Site",
        words: `${s.name} browser`,
        run: { kind: "open", url: s.url },
      });
      list.push({
        id: `site:${s.name}`,
        label: `Change ${s.domain}`,
        hint: "Site",
        words: `${s.name} settings php server folder domain`,
        run: { kind: "go", href: href("sites", s.name) },
      });
    }
    list.push({ id: "new-site", label: "New site", hint: "Site", words: "add create", run: { kind: "go", href: href("sites", NEW) } });
    for (const s of shownServices(m)) {
      const name = serviceLabel(s.name);
      const act = (action: "start" | "stop" | "restart", label: string) =>
        list.push({ id: `${action}:${s.name}`, label: `${label} ${name}`, hint: "Service", words: s.name, run: { kind: "service", action, name: s.name } });
      if (isLive(s)) {
        act("restart", "Restart");
        act("stop", "Stop");
      } else if (s.version && s.status !== "stopping" && !isPool(s.name)) {
        act("start", "Start");
      }
      list.push({
        id: `log:${s.name}`,
        label: `${name} log`,
        hint: "Log",
        words: `${s.name} errors`,
        run: { kind: "go", href: href("services", s.name) },
      });
    }
    if (toStop(m).length > 0) {
      list.push({ id: "stop-all", label: "Stop all services", hint: "Service", run: { kind: "all", action: "stop" } });
    }
    if (toStart(m).length > 0) {
      list.push({ id: "start-all", label: "Start all services", hint: "Service", run: { kind: "all", action: "start" } });
    }
  }
  page("Overview", href("overview"), "home dashboard memory cpu");
  page("Services", href("services"), "on demand logs");
  page("Sites", href("sites"), "domains vhosts");
  if (hasDatabase(m)) page("Databases", href("databases"), "password mysql mariadb postgresql create");
  page("Modules", href("modules"), "install versions php");
  page("Plugins", href("plugins"), "add-ons redis mail marketplace");
  page("Settings", href("settings"), "https certificate theme proxy exit");
  return list;
}

/** The Databases page shows only while a database module is on. */
export function hasDatabase(m: Model): boolean {
  return m.services.some((s) => (s.name === "mariadb" || s.name === "postgresql") && s.module_enabled);
}

/** Commands holding every typed word; those that start with the text first. */
export function search(list: Command[], text: string): Command[] {
  const typed = text.trim().toLowerCase();
  if (!typed) return list;
  const parts = typed.split(/\s+/);
  const rank = (c: Command) => {
    const label = c.label.toLowerCase();
    if (label.startsWith(typed)) return 0;
    if (label.split(/\s+/).some((w) => w.startsWith(parts[0]!))) return 1;
    return 2;
  };
  return list
    .filter((c) => {
      const hay = `${c.label} ${c.words ?? ""}`.toLowerCase();
      return parts.every((p) => hay.includes(p));
    })
    .map((c, i) => ({ c, i, r: rank(c) }))
    .sort((a, b) => a.r - b.r || a.i - b.i)
    .map(({ c }) => c);
}
