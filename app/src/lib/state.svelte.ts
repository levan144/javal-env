// App-wide state: the model, filled from the daemon and kept current by
// pushed events.

import { daemon } from "./daemon";
import { applyEvent, emptyModel, pushSamples } from "./model";
import { toStart, toStop } from "./services";
import type { MetricSample, ServiceInfo, SiteInfo } from "./types";

export const app = $state(emptyModel());

/** Short messages shown at the bottom right; newest last. */
export const toasts = $state<{ id: number; kind: "ok" | "error"; text: string }[]>([]);
let nextToast = 1;

export function toast(kind: "ok" | "error", text: string): void {
  const id = nextToast++;
  toasts.push({ id, kind, text });
  setTimeout(() => {
    const i = toasts.findIndex((t) => t.id === id);
    if (i >= 0) toasts.splice(i, 1);
  }, kind === "error" ? 8000 : 4000);
}

export function errorText(e: unknown): string {
  return e instanceof Error ? e.message : String(e);
}

export async function refreshServices(): Promise<void> {
  const d = await daemon();
  const r = await d.call<{ services: ServiceInfo[] }>("services.list");
  app.services = r.services;
  for (const s of r.services) if (s.status === "running") delete app.startErrors[s.name];
}

export async function refreshSites(): Promise<void> {
  const d = await daemon();
  const r = await d.call<{ sites: SiteInfo[] }>("sites.list");
  app.sites = r.sites;
}

async function refreshMetrics(): Promise<void> {
  const d = await daemon();
  const r = await d.call<{ samples: MetricSample[] }>("metrics.history", {});
  const fresh: Record<string, MetricSample[]> = {};
  pushSamples(fresh, r.samples);
  // Keep anything newer that arrived while the history was in flight.
  for (const [name, h] of Object.entries(app.metrics)) pushSamples(fresh, h);
  app.metrics = fresh;
}

async function refreshAll(): Promise<void> {
  try {
    await Promise.all([refreshServices(), refreshSites(), refreshMetrics()]);
    app.error = null;
  } catch (e) {
    app.error = errorText(e);
  }
}

/**
 * Pushed status changes seen per service. An action's reply is applied only
 * when none arrived meanwhile: events and replies use different
 * connections, so a reply can be older than the last event.
 */
const statusSeen = new Map<string, number>();

let started = false;

/** Connect once: follow connection changes and events, load everything. */
export async function start(): Promise<void> {
  if (started) return;
  started = true;
  const d = await daemon();
  await d.onConnection((c) => {
    app.connected = c.connected;
    app.error = c.connected ? null : (c.error ?? "not connected to the Javal Env service");
    app.otherVersion = c.other_version ?? null;
    // Anything may have changed while disconnected.
    if (c.connected) void refreshAll();
  });
  await d.onNotice((n) => toast(n.kind, n.text));
  await d.onEvent((ev) => {
    if (ev.topic === "service") {
      statusSeen.set(ev.service.name, (statusSeen.get(ev.service.name) ?? 0) + 1);
    }
    const again = applyEvent(app, ev);
    if (again === "services") {
      void refreshServices().catch(() => {});
      // A lost status change can mean a module or version came or went.
      void refreshSites().catch(() => {});
    } else if (again === "metrics") {
      void refreshMetrics().catch(() => {});
    }
  });
}

/** Start the daemon again after it was stopped. */
export async function startDaemon(): Promise<void> {
  try {
    await (await daemon()).startDaemon();
  } catch (e) {
    toast("error", errorText(e));
  }
}

/** The installer closes the app soon after it starts; this long after, it failed. */
const INSTALLER_MS = 3 * 60_000;

/** Install the newest Javal Env. */
export async function installUpdate(): Promise<void> {
  app.updating = true;
  try {
    await (await daemon()).call("app.update");
    setTimeout(() => {
      app.updating = false;
      toast("error", "The update was not installed. Try it again, or get the installer from the website.");
    }, INSTALLER_MS);
  } catch (e) {
    app.updating = false;
    toast("error", errorText(e));
  }
}

/** Replace a daemon left over from before an update. */
export async function restartDaemon(): Promise<void> {
  try {
    await (await daemon()).restartDaemon();
  } catch (e) {
    toast("error", errorText(e));
  }
}

/** Change a setting of one service and report the outcome. */
async function setOnService(method: string, params: { service: string } & Record<string, unknown>): Promise<void> {
  const d = await daemon();
  const seen = statusSeen.get(params.service) ?? 0;
  try {
    const info = await d.call<ServiceInfo>(method, params);
    if (info.message) toast("error", info.message);
    // An event that came meanwhile is newer than this reply.
    if ((statusSeen.get(params.service) ?? 0) !== seen) return;
    const i = app.services.findIndex((s) => s.name === info.name);
    if (i >= 0) app.services[i] = info;
  } catch (e) {
    toast("error", errorText(e));
  }
}

/** Turn on-demand on or off (or change its idle time). */
export function setOnDemand(name: string, enabled: boolean, idleMinutes?: number): Promise<void> {
  return setOnService("services.set_on_demand", {
    service: name,
    enabled,
    ...(idleMinutes === undefined ? {} : { idle_minutes: idleMinutes }),
  });
}

/** Choose the version a service runs; empty for the newest installed. */
export function setVersion(name: string, version: string): Promise<void> {
  return setOnService("services.set_version", { service: name, ...(version ? { version } : {}) });
}

/** Run a service action and report the outcome. */
export async function serviceAction(
  action: "start" | "stop" | "restart",
  name: string,
): Promise<void> {
  const d = await daemon();
  delete app.startErrors[name];
  const seen = statusSeen.get(name) ?? 0;
  try {
    const info = await d.call<ServiceInfo>(`services.${action}`, { service: name });
    if (info.message && action !== "stop") toast("error", info.message);
    // Covers a missed event, but never overrides a newer one.
    if ((statusSeen.get(name) ?? 0) !== seen) return;
    const i = app.services.findIndex((s) => s.name === info.name);
    if (i >= 0) app.services[i] = info;
  } catch (e) {
    toast("error", errorText(e));
    // Kept beside the service too: the toast is gone in seconds.
    if (action !== "stop") app.startErrors[name] = errorText(e);
  }
}

/** Set while "Start all" or "Stop all" works through its list. */
export const all = $state<{ running: "start" | "stop" | null }>({ running: null });

/** Start or stop everything, one service at a time. */
export async function allServices(action: "start" | "stop"): Promise<void> {
  if (all.running) return;
  all.running = action;
  try {
    // Looked up again each time: stopping a web server also stops its pools.
    const left = action === "start" ? toStart : toStop;
    const tried = new Set<string>();
    for (;;) {
      const next = left(app).find((name) => !tried.has(name));
      if (!next || !app.connected) break;
      tried.add(next);
      await serviceAction(action, next);
    }
  } finally {
    all.running = null;
  }
}
