// A fake daemon for working on the UI in a browser. Not bundled into the app
// unless the page runs outside Tauri (it is loaded on demand).

import type { Connection, LogBatch, Transport } from "./daemon";
import { DaemonError } from "./daemon";
import type { DaemonEvent, MetricSample, ServiceInfo, SiteAddParams, SiteInfo } from "./types";

const now = () => Math.floor(Date.now() / 1000);

function service(
  name: string,
  status: ServiceInfo["status"],
  version: string,
  ports: number[],
): ServiceInfo {
  return {
    name,
    module: `ge.javal.env.${name.startsWith("php-") ? "php" : name}`,
    module_enabled: true,
    status,
    version,
    ports,
    log: `C:\\Users\\dev\\AppData\\Local\\Javal\\Env\\logs\\${name}.log`,
    ...(status === "running" ? { pid: 4000 + name.length * 7, since: now() - 3 * 3600 } : {}),
  };
}

export function mockTransport(): Transport {
  const services: ServiceInfo[] = [
    service("apache", "stopped", "2.4.62", [8080, 8443]),
    service("mariadb", "running", "11.4.4", [3307]),
    service("nginx", "running", "1.27.3", [80, 443]),
    service("php-8.3", "running", "8.3.14", [20830, 20831, 20832, 20833]),
    service("postgresql", "stopped", "17.2", [5432]),
  ];
  const sites: SiteInfo[] = [
    {
      name: "shop",
      domain: "shop.test",
      root: "C:\\www\\shop\\public",
      php: "8.3",
      php_version: "8.3.14",
      pool: "php-8.3",
      server: "nginx",
      url: "http://shop.test/",
      https_url: "https://shop.test/",
    },
    {
      name: "blog",
      domain: "blog.test",
      root: "C:\\www\\blog",
      server: "nginx",
      url: "http://blog.test/",
      https_url: "https://blog.test/",
    },
    {
      name: "phpmyadmin",
      domain: "phpmyadmin.test",
      root: "C:\\Users\\dev\\AppData\\Local\\Javal\\Env\\versions\\phpmyadmin\\5.2.3",
      php: "8.3",
      php_version: "8.3.14",
      pool: "php-8.3",
      server: "nginx",
      url: "http://phpmyadmin.test/",
      https_url: "https://phpmyadmin.test/",
      module: "ge.javal.env.phpmyadmin",
    },
  ];
  const eventHandlers = new Set<(ev: DaemonEvent) => void>();
  const emit = (ev: DaemonEvent) => eventHandlers.forEach((h) => h(ev));
  const history: MetricSample[] = [];
  let tick = 0;

  const base: Record<string, [number, number]> = {
    nginx: [0.4, 14 * 2 ** 20],
    mariadb: [1.2, 180 * 2 ** 20],
    "php-8.3": [2.5, 96 * 2 ** 20],
  };
  const sampleNow = (at: number): MetricSample[] =>
    services
      .filter((s) => s.status === "running")
      .map((s) => {
        const [cpu, mem] = base[s.name] ?? [0.5, 20 * 2 ** 20];
        const wave = 0.6 * Math.sin((at / 1000 + s.name.length * 40) / 90) + Math.random() * 0.4;
        return {
          service: s.name,
          at,
          cpu_percent: Math.max(0, cpu * (1 + wave)),
          memory_bytes: Math.round(mem * (1 + 0.05 * wave)),
          processes: s.name.startsWith("php-") ? 4 : 2,
        };
      });
  // Ten minutes of history so charts start filled.
  const start = Date.now() - 300 * 2000;
  for (let i = 0; i < 300; i++) history.push(...sampleNow(start + i * 2000));
  setInterval(() => {
    tick += 1;
    const samples = sampleNow(Date.now());
    history.push(...samples);
    emit({ topic: "metrics", samples });
  }, 2000);

  const setStatus = (name: string, status: ServiceInfo["status"]) => {
    const i = services.findIndex((s) => s.name === name);
    const cur = services[i];
    if (!cur) throw new DaemonError({ code: -32002, message: `unknown service \`${name}\`` });
    const next = service(name, status, cur.version ?? "", cur.ports);
    services[i] = next;
    emit({ topic: "service", service: next });
    return next;
  };

  const handlers: Record<string, (p: any) => unknown> = {
    "daemon.status": () => ({
      version: "0.0.1",
      pid: 1234,
      uptime_secs: 3 * 3600 + tick * 2,
      endpoint: "\\\\.\\pipe\\javal-env-dev-1a2b",
      data_dir: "C:\\Users\\dev\\AppData\\Local\\Javal\\Env",
    }),
    "services.list": () => ({ services: structuredClone(services) }),
    "services.start": (p) => setStatus(p.service, "running"),
    "services.stop": (p) => setStatus(p.service, "stopped"),
    "services.restart": (p) => setStatus(p.service, "running"),
    "services.logs": (p) => ({ lines: fakeLog(p.service, p.lines ?? 100) }),
    "sites.list": () => ({ sites: structuredClone(sites) }),
    "sites.add": (p: SiteAddParams) => {
      if (sites.some((s) => s.name === p.name)) {
        throw new DaemonError({ code: -32602, message: `site \`${p.name}\` already exists` });
      }
      const domain = p.domain ?? `${p.name}.test`;
      const site: SiteInfo = {
        name: p.name,
        domain,
        root: p.root,
        server: p.server ?? "nginx",
        url: `http://${domain}/`,
        https_url: `https://${domain}/`,
        ...(p.php ? { php: p.php, php_version: "8.3.14", pool: "php-8.3" } : {}),
      };
      sites.push(site);
      return site;
    },
    "sites.remove": (p) => {
      const i = sites.findIndex((s) => s.name === p.name);
      if (i < 0) throw new DaemonError({ code: -32002, message: `no site \`${p.name}\`` });
      sites.splice(i, 1);
      return {};
    },
    "metrics.history": () => ({ interval_ms: 2000, samples: history }),
    "versions.installed": () => ({
      versions: [
        { tool: "php", version: "8.3.14", path: "" },
        { tool: "php", version: "8.2.26", path: "" },
      ],
    }),
  };

  return {
    async call<T>(method: string, params?: unknown): Promise<T> {
      await new Promise((r) => setTimeout(r, 120));
      const h = handlers[method];
      if (!h) throw new DaemonError({ code: -32601, message: `unknown method \`${method}\`` });
      return h(params ?? {}) as T;
    },
    async onEvent(h) {
      eventHandlers.add(h);
      return () => eventHandlers.delete(h);
    },
    async onConnection(h: (c: Connection) => void) {
      setTimeout(() => h({ connected: true }), 50);
      return () => {};
    },
    async followLog(svc: string, lines: number, h: (b: LogBatch) => void, _onError: (m: string) => void) {
      h({ service: svc, lines: fakeLog(svc, lines) });
      const id = setInterval(() => h({ service: svc, lines: [logLine(svc, Date.now())] }), 3000);
      return () => clearInterval(id);
    },
    async pickFolder() {
      return "C:\\www\\new-project";
    },
    async openUrl(url: string) {
      window.open(url, "_blank", "noreferrer");
    },
    async startDaemon() {},
  };
}

function logLine(svc: string, at: number): string {
  const t = new Date(at).toISOString().replace("T", " ").slice(0, 19);
  if (svc === "mariadb") return `${t} 0 [Note] InnoDB: Buffer pool(s) load completed`;
  if (svc.startsWith("php-")) return `${t} [notice] fcgi: request served`;
  return `127.0.0.1 - - [${t}] "GET / HTTP/1.1" 200 615`;
}

function fakeLog(svc: string, n: number): string[] {
  const at = Date.now() - n * 5000;
  return Array.from({ length: Math.min(n, 40) }, (_, i) => logLine(svc, at + i * 5000));
}
