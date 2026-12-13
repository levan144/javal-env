// What the app knows about the daemon, and how pushed events change it.
// Plain functions on a plain object, so they are easy to test; the UI wraps
// the object in Svelte state.

import type { DaemonEvent, MetricSample, ServiceInfo, SiteInfo } from "./types";

/** Samples kept per service: one hour at one every 2 s, like the daemon. */
export const HISTORY_LEN = 1800;

export interface Model {
  /** Whether the app has a live connection to the daemon. */
  connected: boolean;
  /** Last connection problem, for the banner. */
  error: string | null;
  services: ServiceInfo[];
  sites: SiteInfo[];
  /** Per service, oldest first. */
  metrics: Record<string, MetricSample[]>;
}

export function emptyModel(): Model {
  return { connected: false, error: null, services: [], sites: [], metrics: {} };
}

/** What the UI must fetch again after an event. */
export type Refetch = "services" | "metrics" | null;

/** Apply one pushed event. Log events are handled by the log view. */
export function applyEvent(m: Model, ev: DaemonEvent): Refetch {
  switch (ev.topic) {
    case "service":
      upsertService(m.services, ev.service);
      return null;
    case "metrics":
      pushSamples(m.metrics, ev.samples);
      return null;
    case "lagged":
      return ev.of === "metrics" ? "metrics" : "services";
    case "log":
      return null;
  }
}

/** Replace the service with the same name, or add it in name order. */
export function upsertService(list: ServiceInfo[], info: ServiceInfo): void {
  const i = list.findIndex((s) => s.name === info.name);
  if (i >= 0) {
    list[i] = info;
    return;
  }
  const at = list.findIndex((s) => s.name.localeCompare(info.name) > 0);
  if (at < 0) list.push(info);
  else list.splice(at, 0, info);
}

/** Add samples, keeping at most `cap` per service. */
export function pushSamples(
  metrics: Record<string, MetricSample[]>,
  samples: MetricSample[],
  cap = HISTORY_LEN,
): void {
  for (const s of samples) {
    const h = (metrics[s.service] ??= []);
    const last = h[h.length - 1];
    // History and live samples can overlap after a reconnect.
    if (last && s.at <= last.at) continue;
    h.push(s);
    if (h.length > cap) h.splice(0, h.length - cap);
  }
}

/** Latest sample of a service that is running, if any. */
export function latest(m: Model, service: string): MetricSample | undefined {
  const h = m.metrics[service];
  return h?.[h.length - 1];
}

export interface Summary {
  running: number;
  total: number;
  failed: number;
  cpu: number;
  memory: number;
}

/** Totals for the dashboard tiles (enabled modules only). */
export function summary(m: Model): Summary {
  const shown = m.services.filter((s) => s.module_enabled);
  let cpu = 0;
  let memory = 0;
  for (const s of shown) {
    if (s.status !== "running") continue;
    const l = latest(m, s.name);
    if (l) {
      cpu += l.cpu_percent;
      memory += l.memory_bytes;
    }
  }
  return {
    running: shown.filter((s) => s.status === "running").length,
    total: shown.length,
    failed: shown.filter((s) => s.status === "failed").length,
    cpu,
    memory,
  };
}
