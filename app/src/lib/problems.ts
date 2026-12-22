// What needs the user, in one list, most urgent first. Each entry says what
// is wrong and what can be done about it from here.

import { serviceLabel } from "./format";
import type { Model } from "./model";
import { href } from "./route";
import { ownSites, shownServices } from "./services";
import type { HostsStatus, TlsStatus } from "./types";

export type Fix =
  | { kind: "start"; service: string; label: string }
  | { kind: "call"; method: "helper.install" | "hosts.sync" | "tls.trust"; label: string };

export interface Problem {
  id: string;
  title: string;
  text: string;
  fix?: Fix;
  /** Where the details are. */
  more?: { href: string; label: string };
}

export function problems(m: Model, hosts: HostsStatus | null, tls: TlsStatus | null): Problem[] {
  const list: Problem[] = [];
  for (const s of shownServices(m)) {
    const name = serviceLabel(s.name);
    const refused = s.status === "running" ? undefined : m.startErrors[s.name];
    const more = { href: href("services", s.name), label: "See the log" };
    if (s.status === "failed" || refused) {
      list.push({
        id: `service:${s.name}`,
        title: refused ? `${name} could not start` : `${name} stopped working`,
        text: refused ?? s.message ?? "Its log says why.",
        fix: { kind: "start", service: s.name, label: "Try again" },
        more,
      });
    } else if (s.on_demand && !s.on_demand.active && s.status !== "running") {
      list.push({
        id: `wake:${s.name}`,
        title: `${name} cannot wake up`,
        text: s.message ?? "A version must be installed, and web servers need the front proxy.",
        more: { href: href("services", s.name), label: "See the service" },
      });
    }
  }
  const sites = ownSites(m);
  for (const s of sites) {
    if (!s.warnings?.length) continue;
    list.push({
      id: `site:${s.name}`,
      title: `${s.domain} needs a look`,
      text: s.warnings.join(" "),
      more: { href: href("sites", s.name), label: "See the site" },
    });
  }
  // Setup steps only matter once there is a site to open.
  if (sites.length === 0) return list;
  const settings = { href: href("settings"), label: "Settings" };
  const missing = hosts ? hosts.wanted.filter((n) => !hosts.mapped.includes(n)) : [];
  if (hosts?.supported && missing.length > 0) {
    list.push(
      hosts.helper
        ? {
            id: "hosts",
            title: "Some addresses do not open yet",
            text: `${missing.join(", ")} ${missing.length === 1 ? "is" : "are"} not set up on this computer.`,
            fix: { kind: "call", method: "hosts.sync", label: "Set up" },
            more: settings,
          }
        : {
            id: "helper",
            title: "Finish setup",
            text: "Windows needs your permission once, so your site addresses open in the browser.",
            fix: { kind: "call", method: "helper.install", label: "Allow" },
            more: settings,
          },
    );
  }
  if (tls?.trusted === false) {
    list.push({
      id: "tls",
      title: "Browsers warn about HTTPS",
      text: "Trust the local certificate once, and your sites open without a warning. It can only sign local names.",
      fix: { kind: "call", method: "tls.trust", label: "Trust certificate" },
      more: settings,
    });
  }
  return list;
}
