import { describe, expect, it } from "vitest";
import { commands, search } from "./commands";
import { emptyModel, pushSamples, type Model } from "./model";
import { problems } from "./problems";
import { href, parseRoute } from "./route";
import { kindOf, monogram, ownSites, portsInUse, shownServices, siteState, stateText, tone, toStart, toStop } from "./services";
import type { HostsStatus, MetricSample, ServiceInfo, SiteInfo, TlsStatus } from "./types";
import { scale, shapes, usage } from "./usage";

const MB = 2 ** 20;
const MINUTE = 60_000;

function svc(name: string, status: ServiceInfo["status"], more: Partial<ServiceInfo> = {}): ServiceInfo {
  return { name, module: name, module_enabled: true, status, version: "1.0", ports: [], log: "", ...more };
}

function site(name: string, more: Partial<SiteInfo> = {}): SiteInfo {
  const domain = `${name}.test`;
  return { name, domain, root: "/www", server: "nginx", url: `http://${domain}/`, https_url: "", ...more };
}

function sample(service: string, at: number, mb: number, cpu = 1): MetricSample {
  return { service, at, cpu_percent: cpu, memory_bytes: mb * MB, processes: 1 };
}

function model(services: ServiceInfo[], sites: SiteInfo[] = []): Model {
  return { ...emptyModel(), connected: true, services, sites };
}

describe("route", () => {
  it("reads and writes pages with a detail", () => {
    expect(parseRoute("#/services/php-8.3")).toEqual({ page: "services", detail: "php-8.3" });
    expect(parseRoute(href("services", "a/b c"))).toEqual({ page: "services", detail: "a/b c" });
    expect(parseRoute("#/sites")).toEqual({ page: "sites", detail: null });
    expect(parseRoute("")).toEqual({ page: "overview", detail: null });
    expect(parseRoute("#/gone/x")).toEqual({ page: "overview", detail: null });
    expect(parseRoute("#/services/%")).toEqual({ page: "services", detail: "%" });
  });
});

describe("services", () => {
  it("knows kinds and monograms, plugins included", () => {
    expect(kindOf("php-8.3")).toBe("php");
    expect(kindOf("php-fpm-exporter")).toBe("other");
    expect(kindOf("other")).toBe("other");
    expect(monogram("nginx")).toBe("Nx");
    expect(monogram("mailpit")).toBe("M");
  });

  it("lists enabled services in one order", () => {
    const m = model([
      svc("apache", "stopped"),
      svc("mailpit", "stopped"),
      svc("mariadb", "stopped"),
      svc("nginx", "stopped", { module_enabled: false }),
      svc("php-8.10", "stopped"),
      svc("php-8.3", "stopped"),
    ]);
    expect(shownServices(m).map((s) => s.name)).toEqual(["mariadb", "php-8.3", "php-8.10", "apache", "mailpit"]);
  });

  it("starts databases first and leaves pools and sleepers alone", () => {
    const m = model([
      svc("apache", "sleeping"),
      svc("mariadb", "failed"),
      svc("nginx", "stopped"),
      svc("php-8.3", "stopped"),
      svc("postgresql", "stopped", { version: undefined }),
      svc("redis", "stopped"),
    ]);
    expect(toStart(m)).toEqual(["mariadb", "redis", "nginx"]);
    expect(toStop(m)).toEqual([]);
  });

  it("stops web servers and their pools before databases", () => {
    const m = model([svc("nginx", "running"), svc("php-8.3", "running"), svc("mariadb", "restarting")]);
    expect(toStop(m)).toEqual(["nginx", "php-8.3", "mariadb"]);
  });

  it("says how a service is", () => {
    const m = model([]);
    expect(stateText(m, svc("mariadb", "running", { ports: [3307] }))).toBe("Running on port 3307");
    expect(stateText(m, svc("mailpit", "running", { ports: [1025, 8025] }))).toBe("Running on ports 1025, 8025");
    expect(stateText(m, svc("php-8.3", "running", { ports: [1, 2] }))).toBe("Running, 2 workers");
    expect(stateText(m, svc("php-8.4", "stopped"))).toBe("Stopped, starts with a site that uses it");
    expect(stateText(m, svc("nginx", "stopped", { version: undefined }))).toBe("Not installed");
    m.startErrors.nginx = "port 80 is in use";
    expect(stateText(m, svc("nginx", "stopped"))).toBe("Could not start");
    expect(tone(m, svc("nginx", "stopped"))).toBe("attention");
  });

  it("lists each port once, and none for a sleeping web server", () => {
    const proxy = { enabled: true, running: true, http_port: 80, https_port: 443, routes: [] };
    const m = model([
      svc("apache", "stopped", { ports: [8080] }),
      svc("mariadb", "sleeping", { ports: [3307] }),
      svc("nginx", "sleeping", { ports: [80, 443] }),
      svc("php-8.3", "running", { ports: [20830, 20831] }),
    ]);
    expect(portsInUse(m, proxy).map((p) => `${p.port} ${p.name}`)).toEqual([
      "80 All sites",
      "443 All sites",
      "3307 MariaDB",
      "20830-20831 PHP 8.3",
    ]);
    expect(portsInUse(m, null)).toHaveLength(2);
  });

  it("trusts a running service over an old error", () => {
    const m = model([svc("nginx", "running")]);
    m.startErrors.nginx = "port 80 is in use";
    expect(tone(m, m.services[0]!)).toBe("running");
    expect(problems(m, null, null)).toEqual([]);
  });

  it("says whether a site answers", () => {
    const m = model([svc("nginx", "running"), svc("apache", "stopped")]);
    expect(siteState(m, site("a", { php: "8.3" }))).toEqual({ tone: "running", text: "PHP 8.3 on Nginx" });
    expect(siteState(m, site("a", { server: "apache" }))).toEqual({ tone: "off", text: "Static files, Apache is not running" });
    expect(siteState(m, site("a", { proxy: 3000 })).text).toBe("Your app on port 3000");
    m.sites = [site("a"), site("phpmyadmin", { module: "ge.javal.env.phpmyadmin" })];
    expect(ownSites(m).map((s) => s.name)).toEqual(["a"]);
  });
});

describe("usage", () => {
  const now = 100 * MINUTE;

  it("averages per step, adds services of one kind and stacks", () => {
    const m = model([]);
    pushSamples(m.metrics, [
      sample("php-8.3", now - 1000, 10),
      sample("php-8.3", now, 20),
      sample("php-8.4", now, 5),
      sample("mariadb", now, 100),
    ]);
    const u = usage(m, "memory", now);
    expect(u.minutes).toBe(5);
    expect(u.series.map((s) => s.kind)).toEqual(["mariadb", "php"]);
    expect(u.series[1]!.values[59]).toBe(20 * MB);
    expect(u.totals[59]).toBe(120 * MB);
    expect(u.ago[59]).toBe(0);
    expect(u.known.filter(Boolean)).toHaveLength(1);
  });

  it("covers as much time as is known, up to an hour", () => {
    const at = (min: number) => {
      const m = model([]);
      pushSamples(m.metrics, [sample("nginx", now - min * MINUTE, 1), sample("nginx", now, 1)]);
      return usage(m, "cpu", now);
    };
    expect(at(4).minutes).toBe(5);
    expect(at(6).minutes).toBe(15);
    expect(at(31).minutes).toBe(60);
    const long = at(90);
    expect(long.minutes).toBe(60);
    // Older readings fall off the left edge.
    expect(long.known[0]).toBe(false);
    expect(usage(model([]), "memory", now)).toMatchObject({ minutes: 5, series: [] });
  });

  it("keeps the last reading at the edge, then lets it age", () => {
    const m = model([]);
    pushSamples(m.metrics, [sample("nginx", now, 1)]);
    expect(usage(m, "memory", now + 3000).known[59]).toBe(true);
    expect(usage(m, "memory", now + 2 * MINUTE).known[59]).toBe(false);
  });

  it("picks round gridlines below the top", () => {
    expect(scale([300 * MB], "memory").lines.map((v) => v / MB)).toEqual([100, 200, 300]);
    expect(scale([5.6], "cpu").lines).toEqual([2, 4, 6]);
    expect(scale([], "cpu").lines.length).toBeGreaterThan(0);
    expect(scale([9000 * MB], "memory").lines.length).toBeLessThanOrEqual(4);
  });

  it("breaks bands where nothing was measured", () => {
    const u = {
      minutes: 5,
      ago: [4, 3, 2, 1, 0],
      known: [true, true, false, true, true],
      totals: [1, 1, 0, 1, 2],
      series: [
        { kind: "nginx" as const, values: [1, 1, 0, 1, 1] },
        { kind: "apache" as const, values: [0, 0, 0, 0, 1] },
      ],
    };
    const [nginx, apache] = shapes(u, 2, 40, 20);
    expect(nginx!.area).toBe("M0,10L10,10L10,20L0,20ZM30,10L40,10L40,20L30,20Z");
    expect(nginx!.line).toBe("M0,10L10,10M30,10L40,10");
    // Apache only gets an edge from the step before it started.
    expect(apache!.line).toBe("M30,10L40,0");
  });
});

describe("problems", () => {
  const hosts = (helper: boolean, mapped: string[] = []): HostsStatus => ({ supported: true, helper, wanted: ["a.test"], mapped });
  const tls = (trusted?: boolean): TlsStatus => ({ ca_cert: "", exists: true, trusted, permitted: [] });

  it("finds nothing when all is well", () => {
    expect(problems(model([svc("nginx", "running")], [site("a")]), hosts(true, ["a.test"]), tls(true))).toEqual([]);
    // Unknown is not a problem.
    expect(problems(model([], [site("a")]), null, tls(undefined))).toEqual([]);
  });

  it("tells a refused start from a crash", () => {
    const m = model([svc("mariadb", "stopped"), svc("nginx", "failed", { message: "exited with code 1" })]);
    m.startErrors.mariadb = "port 3307 is in use";
    expect(problems(m, null, null).map((p) => [p.title, p.text])).toEqual([
      ["MariaDB could not start", "port 3307 is in use"],
      ["Nginx stopped working", "exited with code 1"],
    ]);
  });

  it("asks for setup only once there is a site", () => {
    expect(problems(model([]), hosts(false), tls(false))).toEqual([]);
    const m = model([], [site("a")]);
    expect(problems(m, hosts(false), tls(false)).map((p) => p.id)).toEqual(["helper", "tls"]);
    expect(problems(m, hosts(true), null).map((p) => p.id)).toEqual(["hosts"]);
    expect(problems(m, { ...hosts(false), supported: false }, null)).toEqual([]);
  });

  it("reports sites with warnings and services that cannot wake", () => {
    const m = model(
      [svc("nginx", "stopped", { on_demand: { idle_minutes: 15, active: false } })],
      [site("a", { warnings: ["PHP 8.1 is not installed"] })],
    );
    expect(problems(m, null, null).map((p) => p.id)).toEqual(["wake:nginx", "site:a"]);
  });
});

describe("commands", () => {
  const m = model([svc("mariadb", "stopped"), svc("nginx", "running"), svc("php-8.3", "stopped")], [site("shop")]);
  const ids = (text: string) => search(commands(m), text).map((c) => c.id);

  it("offers what makes sense now", () => {
    const all = commands(m).map((c) => c.id);
    expect(all).toContain("start:mariadb");
    expect(all).toContain("stop:nginx");
    expect(all).not.toContain("start:nginx");
    expect(all).not.toContain("start:php-8.3");
    expect(new Set(all).size).toBe(all.length);
  });

  it("only moves between pages while disconnected", () => {
    expect(commands({ ...m, connected: false }).every((c) => c.run.kind === "go")).toBe(true);
  });

  it("finds by every word, best first", () => {
    expect(ids("shop")[0]).toBe("open:shop");
    expect(ids("rest ngi")).toEqual(["restart:nginx"]);
    expect(ids("mysql")).toEqual(["go:#/databases"]);
    expect(ids("zzz")).toEqual([]);
    expect(ids("  ")).toHaveLength(commands(m).length);
  });
});
