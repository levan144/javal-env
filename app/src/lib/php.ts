import type { AvailableTool, PhpExtension } from "./types";

/** Limits as the dialog edits them, with what the daemon accepts. */
export const LIMITS = [
  { key: "memory_mb", label: "Memory", unit: "MB", min: 16, max: 65536 },
  { key: "upload_mb", label: "Largest upload", unit: "MB", min: 1, max: 16384 },
  { key: "max_seconds", label: "Time limit", unit: "seconds", min: 0, max: 86400 },
] as const;

/** Whole number in the range, or null. */
export function parseLimit(text: string, min: number, max: number): number | null {
  const t = text.trim();
  if (!/^\d{1,9}$/.test(t)) return null;
  const n = Number(t);
  return n >= min && n <= max ? n : null;
}

/**
 * Extensions to show for one PHP version: what it has, and what the registry
 * offers for it as tools named `php-8.4-redis`.
 */
export function withOffered(have: PhpExtension[], php: string, tools: AvailableTool[]): PhpExtension[] {
  const prefix = `php-${php}-`;
  const more = tools
    .filter((t) => t.tool.startsWith(prefix))
    .map((t) => t.tool.slice(prefix.length))
    .filter((name) => !have.some((e) => e.name === name))
    .map((name) => ({ name, on: false, installed: false }));
  return [...have, ...more].sort((a, b) => a.name.localeCompare(b.name));
}
