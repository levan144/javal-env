// How services look and read across the app: one colour, monogram, place in
// the order and plain-words state per service.

import { serviceLabel } from "./format";
import type { Model } from "./model";
import type { ProxyStatus, ServiceInfo, SiteInfo } from "./types";

/**
 * Services drawn as one, bottom of the usage chart first. The colours are
 * checked for colour blindness in this order, so keep it. Everything a
 * plugin adds shares `other`: made-up hues would not be told apart.
 */
export const KINDS = ["mariadb", "php", "nginx", "apache", "postgresql", "other"] as const;
export type Kind = (typeof KINDS)[number];

export const KIND_LABEL: Record<Kind, string> = {
  mariadb: "MariaDB",
  php: "PHP",
  nginx: "Nginx",
  apache: "Apache",
  postgresql: "PostgreSQL",
  other: "Other",
};

const MONOGRAM: Partial<Record<Kind, string>> = {
  mariadb: "Ma",
  php: "Ph",
  nginx: "Nx",
  apache: "Ap",
  postgresql: "Pg",
};

export function kindOf(service: string): Kind {
  if (isPool(service)) return "php";
  return KINDS.find((k) => k === service && k !== "other" && k !== "php") ?? "other";
}

/** A PHP pool: it starts and stops with the web servers. */
export function isPool(service: string): boolean {
  return /^php-\d/.test(service);
}

/** A web server that serves sites, behind the front proxy when that is on. */
function isServer(service: string): boolean {
  return service === "nginx" || service === "apache";
}

export function kindColor(kind: Kind): string {
  return `var(--svc-${kind})`;
}

export function monogram(service: string): string {
  const known = MONOGRAM[kindOf(service)];
  if (known) return known;
  // One letter for the rest, so none reads as a built-in one.
  return service.charAt(0).toUpperCase();
}

/** Services of modules that are on, in the order the app lists them. */
export function shownServices(m: Model): ServiceInfo[] {
  return m.services
    .filter((s) => s.module_enabled)
    .sort(
      (a, b) =>
        KINDS.indexOf(kindOf(a.name)) - KINDS.indexOf(kindOf(b.name)) ||
        a.name.localeCompare(b.name, undefined, { numeric: true }),
    );
}

/** Has a process, or is about to. */
export function isLive(s: ServiceInfo): boolean {
  return s.status === "running" || s.status === "restarting";
}

/** `running`, `asleep`, `attention` or `off`: the colour of a state dot. */
export type Tone = "running" | "asleep" | "attention" | "off";

export function tone(m: Model, s: ServiceInfo): Tone {
  if (s.status === "running") return "running";
  if (s.status === "failed" || s.status === "restarting" || m.startErrors[s.name]) return "attention";
  return s.status === "sleeping" ? "asleep" : "off";
}

/** The state in words, such as `Running on port 3307`. */
export function stateText(m: Model, s: ServiceInfo): string {
  switch (s.status) {
    case "running":
      // A pool's workers have ports of their own that nobody types in.
      if (isPool(s.name)) return `Running, ${s.ports.length} worker${s.ports.length === 1 ? "" : "s"}`;
      if (s.ports.length === 0) return "Running";
      return `Running on port${s.ports.length === 1 ? "" : "s"} ${s.ports.join(", ")}`;
    case "restarting":
      return "Stopped working, starting again";
    case "stopping":
      return "Stopping";
    case "failed":
      return "Stopped working";
    case "sleeping":
      return "Asleep, wakes when needed";
    case "stopped":
      if (m.startErrors[s.name]) return "Could not start";
      if (isPool(s.name)) return "Stopped, starts with a site that uses it";
      return s.version ? "Stopped" : "Not installed";
  }
}

/**
 * What "Stop all" stops, in order: web servers (they take their pools with
 * them) before the databases, or a last request finds its database gone, or
 * wakes it again when it runs on demand.
 */
export function toStop(m: Model): string[] {
  return ordered(m, isLive, (name) => (isServer(name) ? 0 : isPool(name) ? 1 : 2));
}

/**
 * What "Start all" starts, in order: databases before the web servers that
 * need them. Pools come with the web servers, and sleeping services wake on
 * their own.
 */
export function toStart(m: Model): string[] {
  const pick = (s: ServiceInfo) => !isPool(s.name) && !!s.version && (s.status === "stopped" || s.status === "failed");
  return ordered(m, pick, (name) => (isServer(name) ? 1 : 0));
}

function ordered(m: Model, pick: (s: ServiceInfo) => boolean, step: (name: string) => number): string[] {
  return shownServices(m)
    .filter(pick)
    .map((s) => s.name)
    .sort((a, b) => step(a) - step(b));
}

export interface PortUse {
  /** One port, or a range such as `20830-20833`. */
  port: string;
  name: string;
  /** Null for the front proxy. */
  service: string | null;
}

/** Ports taken on this computer, by the front proxy and by each service. */
export function portsInUse(m: Model, proxy: ProxyStatus | null): PortUse[] {
  const list: PortUse[] = [];
  if (proxy?.running) {
    for (const p of [proxy.http_port, proxy.https_port]) {
      if (p !== undefined) list.push({ port: `${p}`, name: "All sites", service: null });
    }
  }
  for (const s of shownServices(m)) {
    // A sleeping service's ports are held for it, except a web server's:
    // the front proxy wakes that one, and it has no port until then.
    if (!isLive(s) && !(s.status === "sleeping" && !isServer(s.name))) continue;
    const name = serviceLabel(s.name);
    // A pool has a port per worker, one after the other.
    const ports =
      isPool(s.name) && s.ports.length > 1 ? [`${Math.min(...s.ports)}-${Math.max(...s.ports)}`] : s.ports.map(String);
    for (const port of ports) list.push({ port, name, service: s.name });
  }
  return list;
}

/** Sites the user added; the rest come with a module, like phpMyAdmin. */
export function ownSites(m: Model): SiteInfo[] {
  return m.sites.filter((s) => !s.module);
}

/** Whether a site answers now, as a dot and a few words. */
export function siteState(m: Model, site: SiteInfo): { tone: Tone; text: string } {
  if (site.proxy) return { tone: "off", text: `Your app on port ${site.proxy}` };
  const php = site.php ? `PHP ${site.php}` : "Static files";
  const server = m.services.find((s) => s.name === site.server);
  const name = serviceLabel(site.server);
  if (site.warnings?.length) return { tone: "attention", text: `${php} on ${name}` };
  if (!server || !server.module_enabled) return { tone: "off", text: `${php}, needs ${name}` };
  const t = tone(m, server);
  if (t === "running" || t === "asleep") return { tone: t, text: `${php} on ${name}` };
  return { tone: t, text: `${php}, ${name} is not running` };
}
