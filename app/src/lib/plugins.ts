// Plain helpers for the plugin pages, kept out of the components so they
// can be tested.

import type { AvailablePlugin, PluginPermissions, ScalarSetting, SettingInfo, SettingValue } from "./types";

/** Form state of one setting: text, a checkbox, or rows of a list. */
export type RawRow = Record<string, string | boolean>;
export type RawSetting = string | boolean | RawRow[];

/** One line per thing a plugin will do, for the review before install. */
export function permissionLines(p: PluginPermissions): string[] {
  const out: string[] = [];
  if (p.ports.length > 0) {
    out.push(`Listens on 127.0.0.1 port${p.ports.length > 1 ? "s" : ""} ${p.ports.join(", ")}`);
  }
  if (p.binaries.length > 0) out.push(`Adds command${p.binaries.length > 1 ? "s" : ""} ${p.binaries.join(", ")}`);
  if (p.services.length > 0) out.push(`Runs service${p.services.length > 1 ? "s" : ""} ${p.services.join(", ")}`);
  if (p.setup_steps > 0) {
    out.push(`Runs ${p.setup_steps} setup step${p.setup_steps > 1 ? "s" : ""} before its first start`);
  }
  if (p.keeps_running) out.push("Keeps running after Javal Env exits");
  const actions = p.actions ?? [];
  if (actions.length > 0) {
    out.push(`Offers action${actions.length > 1 ? "s" : ""} you run yourself: ${actions.join(", ")}`);
  }
  const web = p.web ?? [];
  if (web.length > 0) out.push(`Serves a web page at ${web.join(", ")}`);
  const code = p.code ?? [];
  if (code.length > 0) {
    out.push(`Runs its own code in a sandbox, with no files but its services' own: ${code.join(", ")}`);
  }
  const programs = p.code_programs ?? [];
  if (programs.length > 0) {
    out.push(`Its code may run the program${programs.length > 1 ? "s" : ""} ${programs.join(", ")}`);
  }
  if (p.code_connects) out.push("Its code may connect to its own ports");
  if (out.length === 0) out.push("No services, commands or ports");
  return out;
}

/** Categories the Plugins page filters by; anything else counts as "other". */
export const PLUGIN_CATEGORIES: [string, string][] = [
  ["", "All"],
  ["cache", "Cache"],
  ["database", "Databases"],
  ["mail", "Mail"],
  ["search", "Search"],
  ["storage", "Storage"],
  ["queue", "Queues"],
  ["web-server", "Web servers"],
  ["web-app", "Web apps"],
  ["language", "Languages"],
  ["tool", "Tools"],
  ["other", "Other"],
];

function categoryOf(p: AvailablePlugin): string {
  const c = p.category ?? "other";
  return PLUGIN_CATEGORIES.some(([id]) => id === c && id !== "") ? c : "other";
}

/** Plugins matching a search text and category ("" = all), official first. */
export function filterAvailable(list: AvailablePlugin[], query: string, category: string): AvailablePlugin[] {
  const q = query.trim().toLowerCase();
  return list
    .filter((p) => !category || categoryOf(p) === category)
    .filter(
      (p) =>
        !q ||
        p.id.toLowerCase().includes(q) ||
        p.name.toLowerCase().includes(q) ||
        p.description.toLowerCase().includes(q),
    )
    .sort((a, b) => Number(b.official) - Number(a.official) || a.name.localeCompare(b.name));
}

/** Short label for where a plugin came from. */
export function sourceLabel(source: string): string {
  if (source === "official") return "Official";
  if (source === "local") return "Local folder (unsigned)";
  return source.replace(/^[a-z]+:\/\//, "").replace(/\/$/, "");
}

/**
 * The value to send for a setting edited as text in the form, or an error
 * message. The daemon checks again; this only gives quick feedback.
 */
export function parseSetting(s: SettingInfo, raw: RawSetting): { value: SettingValue } | { error: string } {
  if (s.kind === "list") return parseList(s, Array.isArray(raw) ? raw : []);
  if (Array.isArray(raw)) return { error: "Expected a single value" };
  switch (s.kind) {
    case "bool":
      return { value: raw === true || raw === "true" };
    case "port":
    case "int": {
      const text = String(raw).trim();
      if (!/^-?\d+$/.test(text)) return { error: "Enter a whole number" };
      const n = Number(text);
      if (!Number.isSafeInteger(n)) return { error: "Too large" };
      const min = s.kind === "port" ? Math.max(s.min ?? 1024, 1024) : s.min;
      const max = s.kind === "port" ? Math.min(s.max ?? 65535, 65535) : s.max;
      if (min !== null && n < min) return { error: `At least ${min}` };
      if (max !== null && n > max) return { error: `At most ${max}` };
      return { value: n };
    }
    case "choice":
      return s.choices.includes(String(raw)) ? { value: String(raw) } : { error: "Pick one of the choices" };
    default: {
      const text = String(raw);
      // Same rules as the daemon: UTF-8 bytes, and Unicode control characters.
      if (new TextEncoder().encode(text).length > 256) return { error: "Too long (at most 256 bytes)" };
      if (/[{}\u0000-\u001f\u007f-\u009f]/.test(text)) return { error: "No braces or control characters" };
      if (s.required && text.trim() === "") return { error: "Required" };
      return { value: text };
    }
  }
}

function parseList(s: SettingInfo, rows: RawRow[]): { value: SettingValue } | { error: string } {
  const fields = s.fields ?? [];
  const max = s.max_items ?? 100;
  if (rows.length > max) return { error: `At most ${max} items` };
  const out: Record<string, ScalarSetting>[] = [];
  for (const [i, row] of rows.entries()) {
    const item: Record<string, ScalarSetting> = {};
    for (const f of fields) {
      const r = parseSetting(f, row[f.key] ?? rawOf(f, f.default));
      if ("error" in r) return { error: `Item ${i + 1}, ${f.label || f.key}: ${r.error}` };
      item[f.key] = r.value as ScalarSetting;
    }
    out.push(item);
  }
  if (s.unique) {
    const seen = new Set<string>();
    for (const item of out) {
      const v = String(item[s.unique]);
      if (seen.has(v)) return { error: `"${v}" is used twice` };
      seen.add(v);
    }
  }
  return { value: out };
}

/** The form state for a value. */
export function rawOf(s: SettingInfo, v: SettingValue): RawSetting {
  if (s.kind === "list") {
    const items = Array.isArray(v) ? v : [];
    return items.map((item) =>
      Object.fromEntries((s.fields ?? []).map((f) => [f.key, rawOf(f, item[f.key] ?? f.default) as string | boolean])),
    );
  }
  if (s.kind === "bool") return v === true;
  return Array.isArray(v) ? "" : String(v);
}

/** A new list row: every field at its default. */
export function newRow(s: SettingInfo): RawRow {
  return Object.fromEntries((s.fields ?? []).map((f) => [f.key, rawOf(f, f.default) as string | boolean]));
}

/** Settings whose value differs from what is in effect now. */
export function changedSettings(
  settings: SettingInfo[],
  edits: Record<string, SettingValue>,
): Record<string, SettingValue> {
  const out: Record<string, SettingValue> = {};
  for (const s of settings) {
    const v = edits[s.key];
    if (v !== undefined && canonical(v) !== canonical(s.value)) out[s.key] = v;
  }
  return out;
}

/** JSON with object keys sorted, so field order does not count as a change. */
function canonical(v: SettingValue): string {
  return JSON.stringify(v, (_, x: unknown) =>
    x && typeof x === "object" && !Array.isArray(x)
      ? Object.fromEntries(Object.entries(x as Record<string, unknown>).sort(([a], [b]) => a.localeCompare(b)))
      : x,
  );
}
