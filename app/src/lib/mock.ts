// A fake daemon for working on the UI in a browser. Not bundled into the app
// unless the page runs outside Tauri (it is loaded on demand).

import type { Connection, LogBatch, Transport } from "./daemon";
import { DaemonError } from "./daemon";
import type {
  ActionInfo,
  AvailablePlugin,
  DaemonEvent,
  DbCredentials,
  DbInfo,
  HostsStatus,
  MetricSample,
  ModuleInfo,
  PhpInfo,
  PhpSetParams,
  PluginInfo,
  PluginSourceInfo,
  ServiceInfo,
  SettingInfo,
  SiteAddParams,
  SiteCreateParams,
  SiteConfig,
  SiteInfo,
  TlsStatus,
} from "./types";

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
    ...(name.startsWith("php-") ? {} : { on_demand_capable: true }),
    ...(status === "running" ? { pid: 4000 + name.length * 7, since: now() - 3 * 3600 } : {}),
  };
}

export function mockTransport(): Transport {
  const services: ServiceInfo[] = [
    { ...service("apache", "sleeping", "2.4.62", [80, 443]), on_demand: { idle_minutes: 15, active: true } },
    service("mailpit", "running", "1.21.8", [1025, 8025]),
    { ...service("mariadb", "running", "11.4.4", [3307]), data_version: "11.4.4" },
    service("nginx", "running", "1.27.3", [18080]),
    service("php-8.3", "running", "8.3.14", [20830, 20831, 20832, 20833]),
    {
      ...service("postgresql", "failed", "17.2", [5432]),
      message: "port 5432 is already in use by postgres.exe (process 4312), so postgresql cannot start",
    },
  ];
  const php: PhpInfo = {
    php: "8.3",
    version: "8.3.14",
    memory_mb: 512,
    upload_mb: 128,
    max_seconds: 120,
    extensions: [
      ...["bz2", "curl", "exif", "ffi", "fileinfo", "ftp", "gd", "gettext", "gmp", "intl", "ldap", "mbstring"],
      ...["mysqli", "opcache", "openssl", "pdo_mysql", "pdo_pgsql", "pdo_sqlite", "pgsql", "soap", "sockets"],
      ...["sodium", "sqlite3", "tidy", "xdebug", "xsl", "zip"],
    ].map((name) => ({
      name,
      installed: name !== "xdebug",
      on: !["bz2", "ffi", "ftp", "gettext", "gmp", "ldap", "opcache", "soap", "sockets", "tidy", "xdebug", "xsl"].includes(name),
    })),
    custom_ini: "C:\\Users\\dev\\AppData\\Local\\Javal\\Env\\services\\php-8.3\\conf.d\\custom.ini",
  };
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
      folder: "C:\\www\\shop",
      project: "Laravel",
    },
    {
      name: "blog",
      domain: "blog.test",
      root: "C:\\www\\blog",
      server: "nginx",
      url: "http://blog.test/",
      https_url: "https://blog.test/",
      folder: "C:\\www\\blog",
      routes: [{ path: "/socket", port: 6001 }],
    },
    {
      name: "api",
      domain: "api.test",
      root: "",
      proxy: 3000,
      server: "app",
      url: "http://api.test/",
      https_url: "https://api.test/",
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
  const mod = (tool: string, name: string, category: string, description: string, enabled: boolean, installed: string[]): ModuleInfo => ({
    id: `ge.javal.env.${tool}`,
    name,
    tool,
    category,
    description,
    enabled,
    binaries: [tool],
    installed,
  });
  const modules: ModuleInfo[] = [
    mod("nginx", "Nginx", "web-server", "Fast web server; serves sites on ports 80 and 443.", true, ["1.27.3", "1.26.2"]),
    mod("apache", "Apache", "web-server", "Apache HTTP Server on ports 8080 and 8443.", true, ["2.4.62"]),
    mod("php", "PHP", "language", "PHP for your sites and the command line.", true, ["8.3.14", "8.2.26"]),
    mod("mariadb", "MariaDB", "database", "MySQL-compatible database on port 3307.", true, ["11.8.2", "11.4.4"]),
    mod("postgresql", "PostgreSQL", "database", "PostgreSQL database on port 5432.", true, ["17.2"]),
    mod("phpmyadmin", "phpMyAdmin", "web-app", "Manage MariaDB in the browser at phpmyadmin.test.", true, ["5.2.3"]),
    mod("composer", "Composer", "tool", "PHP dependency manager.", false, []),
    {
      ...mod("mailpit", "Mailpit", "mail", "Catches every email your apps send and shows it in a web inbox.", true, ["1.21.8"]),
      plugin: true,
      web: [{ domain: "mailpit.test", url: "https://mailpit.test/", service: "mailpit", port: 8025 }],
    },
  ];
  const offered: Record<string, string[]> = {
    nginx: ["1.27.3", "1.26.2"],
    apache: ["2.4.62"],
    php: ["8.4.2", "8.3.14", "8.2.26", "8.1.31"],
    mariadb: ["11.4.4", "10.11.10"],
    postgresql: ["17.2", "16.6"],
    phpmyadmin: ["5.2.3"],
    composer: ["2.8.4"],
    "php-8.3-xdebug": ["3.4.1"],
    "php-8.3-redis": ["6.1.0"],
  };
  const moduleFor = (tool: string): ModuleInfo => {
    const m = modules.find((x) => x.tool === tool);
    if (!m) throw new DaemonError({ code: -32002, message: `unknown tool \`${tool}\`` });
    return m;
  };
  const addSite = (p: SiteAddParams): SiteInfo => {
    if (sites.some((s) => s.name === p.name)) {
      throw new DaemonError({ code: -32602, message: `site \`${p.name}\` already exists` });
    }
    const domain = p.domain ?? `${p.name}.test`;
    const site: SiteInfo = {
      name: p.name,
      domain,
      root: p.root,
      ...(p.proxy ? { proxy: p.proxy } : { folder: p.root.replace(/[\\/]public$/, "") }),
      ...(p.routes?.length ? { routes: p.routes } : {}),
      server: p.proxy ? "app" : (p.server ?? "nginx"),
      url: `http://${domain}/`,
      https_url: `https://${domain}/`,
      ...(p.php ? { php: p.php, php_version: "8.3.14", pool: "php-8.3" } : {}),
    };
    sites.push(site);
    return site;
  };
  const setModule = (id: string, on: boolean): ModuleInfo => {
    const m = modules.find((x) => x.id === id || x.tool === id);
    if (!m) throw new DaemonError({ code: -32002, message: `unknown module \`${id}\`` });
    m.enabled = on;
    for (const svc of services) if (svc.module === m.id) svc.module_enabled = on;
    return structuredClone(m);
  };
  // Plugins: two on offer, one installed.
  const perms = (ports: number[], name: string, steps = 0) => ({
    ports,
    binaries: [name],
    services: [name],
    keeps_running: false,
    setup_steps: steps,
  });
  const offeredPlugins: AvailablePlugin[] = [
    {
      id: "ge.javal.env.mailpit",
      name: "Mailpit",
      version: "1.1.0",
      description: "Catches outgoing mail from your sites and shows it in the browser.",
      author: "Javal",
      license: "MIT",
      homepage: "https://mailpit.axllent.org/",
      category: "mail",
      source: "official",
      source_url: "https://registry.env.javal.ge/",
      official: true,
      permissions: perms([1025, 8025], "mailpit"),
      installed_version: "1.0.0",
      update: true,
    },
    {
      id: "ge.javal.env.valkey",
      name: "Valkey",
      version: "8.0.1",
      description: "Redis-compatible in-memory cache.",
      author: "Javal",
      license: "BSD-3-Clause",
      homepage: null,
      category: "cache",
      source: "official",
      source_url: "https://registry.env.javal.ge/",
      official: true,
      permissions: perms([6379], "valkey", 1),
      installed_version: null,
      update: false,
    },
  ];
  const installedPlugins: PluginInfo[] = [
    {
      id: "ge.javal.env.mailpit",
      name: "Mailpit",
      version: "1.0.0",
      author: "Javal",
      license: "MIT",
      description: "Catches outgoing mail from your sites and shows it in the browser.",
      homepage: null,
      source: "official",
      enabled: true,
      error: null,
      permissions: { ...perms([1025, 8025], "mailpit"), actions: ["clear", "send-test"] },
    },
  ];
  const pluginActions: Record<string, ActionInfo[]> = {
    "ge.javal.env.mailpit": [
      {
        id: "send-test",
        label: "Send a test mail",
        description: "Sends one message to the SMTP port.",
        inputs: [
          { key: "to", kind: "string", label: "To", description: "", default: "dev@example.test", value: null as unknown as string, min: null, max: null, choices: [], required: true },
        ],
        confirm: null,
        service: "mailpit",
        requires_running: true,
      },
      {
        id: "clear",
        label: "Delete all messages",
        description: "",
        inputs: [],
        confirm: "Delete every caught message?",
        service: "mailpit",
        requires_running: true,
      },
    ],
  };
  const pluginSources: PluginSourceInfo[] = [
    { name: "official", url: "https://registry.env.javal.ge/", key: "", official: true },
  ];
  const pluginSettings: Record<string, SettingInfo[]> = {
    "ge.javal.env.mailpit": [
      { key: "smtp_port", kind: "port", label: "SMTP port", description: "Point your app's mailer here.", default: 1025, value: 1025, min: null, max: null, choices: [] },
      { key: "ui_port", kind: "port", label: "Web UI port", description: "", default: 8025, value: 8025, min: null, max: null, choices: [] },
      { key: "verbose", kind: "bool", label: "Verbose log", description: "", default: false, value: false, min: null, max: null, choices: [] },
      { key: "ui_password", kind: "secret", label: "Web UI password", description: "Empty means no password.", default: "", value: "", min: null, max: null, choices: [] },
      {
        key: "relay_users",
        kind: "list",
        label: "SMTP users",
        description: "Accounts your app may sign in with.",
        default: [],
        value: [{ name: "app", password: "app-secret", admin: false }],
        min: null,
        max: null,
        choices: [],
        unique: "name",
        max_items: 20,
        fields: [
          { key: "name", kind: "string", label: "Name", description: "", default: "", value: null as unknown as string, min: null, max: null, choices: [], required: true },
          { key: "password", kind: "secret", label: "Password", description: "", default: "", value: null as unknown as string, min: null, max: null, choices: [], required: true },
          { key: "admin", kind: "bool", label: "Admin", description: "", default: false, value: null as unknown as boolean, min: null, max: null, choices: [] },
        ],
      },
    ],
  };
  const installPlugin = (id: string): PluginInfo => {
    const offer = offeredPlugins.find((p) => p.id === id);
    if (!offer) throw new DaemonError({ code: -32002, message: `no plugin source offers ${id}` });
    offer.installed_version = offer.version;
    offer.update = false;
    const info: PluginInfo = {
      id,
      name: offer.name,
      version: offer.version,
      author: offer.author,
      license: offer.license,
      description: offer.description,
      homepage: offer.homepage,
      source: offer.official ? "official" : offer.source_url,
      enabled: true,
      error: null,
      permissions: offer.permissions,
    };
    const i = installedPlugins.findIndex((p) => p.id === id);
    if (i >= 0) installedPlugins[i] = info;
    else installedPlugins.push(info);
    return structuredClone(info);
  };
  const superuser = (service: string) => (service === "postgresql" ? "postgres" : "root");
  const databases: Record<string, DbInfo[]> = {
    mariadb: [
      { name: "blog", size_bytes: 14_200_000 },
      { name: "shop", size_bytes: 248_000_000 },
      { name: "shop_test", size_bytes: 610_000 },
    ],
  };
  const passwords: Record<string, string> = { root: "q8XkT2mVb7Lp4RwN9sHc3JdF", postgres: "Zt6Yp2Hn8Rk4Wm3Qx7Vb5Lc9" };
  const creds = (service: string, user?: string): DbCredentials => {
    const u = user ?? superuser(service);
    const port = service === "postgresql" ? 5432 : 3307;
    const scheme = service === "postgresql" ? "postgresql" : "mysql";
    const password = passwords[u];
    return {
      service,
      host: "127.0.0.1",
      port,
      user: u,
      password,
      url: `${scheme}://${u}:${password}@127.0.0.1:${port}/`,
    };
  };
  const tls: TlsStatus = {
    ca_cert: "C:\\Users\\dev\\AppData\\Local\\Javal\\Env\\tls\\ca.crt",
    exists: true,
    fingerprint: "3f9a1c0e7b2d4a6f8e1c3b5d7f9a0c2e4b6d8f1a3c5e7b9d0f2a4c6e8b1d3f5a",
    expires: now() + 9 * 365 * 86400,
    trusted: false,
    permitted: [".test", ".localhost"],
  };
  let helper = false;
  const settings = { keep_databases_running: false, front_proxy: true, start_with_windows: false };
  const hostsStatus = (): HostsStatus => {
    const wanted = sites.map((x) => x.domain);
    return { supported: true, helper, wanted, mapped: helper ? wanted : [] };
  };
  const eventHandlers = new Set<(ev: DaemonEvent) => void>();
  const emit = (ev: DaemonEvent) => eventHandlers.forEach((h) => h(ev));
  const history: MetricSample[] = [];
  let tick = 0;

  const base: Record<string, [number, number]> = {
    nginx: [0.4, 14 * 2 ** 20],
    mariadb: [1.2, 180 * 2 ** 20],
    "php-8.3": [2.5, 96 * 2 ** 20],
    apache: [0.6, 42 * 2 ** 20],
    mailpit: [0.1, 22 * 2 ** 20],
  };
  const sampleNow = (at: number, alsoRan = ""): MetricSample[] =>
    services
      .filter((s) => s.status === "running" || s.name === alsoRan)
      .map((s) => {
        const [cpu, mem] = base[s.name] ?? [0.5, 20 * 2 ** 20];
        const wave = 0.6 * Math.sin((at / 1000 + s.name.length * 40) / 190) + Math.random() * 0.4;
        return {
          service: s.name,
          at,
          cpu_percent: Math.max(0, cpu * (1 + wave)),
          memory_bytes: Math.round(mem * (1 + 0.05 * wave)),
          processes: s.name.startsWith("php-") ? 4 : 2,
        };
      });
  // An hour of history so charts start filled; Apache fell asleep on the way.
  const start = Date.now() - 1800 * 2000;
  for (let i = 0; i < 1800; i++) history.push(...sampleNow(start + i * 2000, i < 700 ? "apache" : ""));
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
    const asleep = status === "stopped" && cur.on_demand?.active;
    const next = {
      ...service(name, asleep ? "sleeping" : status, cur.version ?? "", cur.ports),
      ...(cur.on_demand ? { on_demand: cur.on_demand } : {}),
      ...(cur.chosen_version ? { chosen_version: cur.chosen_version } : {}),
      ...(cur.data_version ? { data_version: cur.data_version } : {}),
    };
    services[i] = next;
    emit({ topic: "service", service: next });
    return next;
  };

  /** Rules files by path. */
  const rules = new Map([["C:\\Users\\you\\AppData\\Roaming\\Javal\\Env\\sites\\shop.nginx.conf", "# Longer uploads for product photos\nclient_max_body_size 64m;\n\nlocation /build/ {\n    expires 7d;\n    add_header Cache-Control \"public\";\n}\n"]]);
  function siteConfig(name: string): SiteConfig {
    const site = sites.find((s) => s.name === name);
    if (!site) throw new DaemonError({ code: -32002, message: `no site named \`${name}\`` });
    const path = `C:\\Users\\you\\AppData\\Roaming\\Javal\\Env\\sites\\${name}.${site.server}.conf`;
    const own = rules.get(path) ?? "";
    const root = site.root.replaceAll("\\", "/");
    const include = own ? `    include      "${path.replaceAll("\\", "/")}";\n` : "";
    const file =
      site.server === "nginx"
        ? `# Site \`${name}\`. Written by Javal Env from sites/${name}.toml; edits are lost.\nserver {\n    listen       127.0.0.1:18080;\n    server_name  ${site.domain};\n    root         "${root}";\n${include}    index        index.php index.html index.htm;\n\n    location / {\n        try_files $uri $uri/ /index.php?$query_string;\n    }\n}\n`
        : "";
    return { name, server: site.server, rules: own, path, file };
  }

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
    "services.set_on_demand": (p) => {
      const cur = services.find((s) => s.name === p.service);
      if (!cur) throw new DaemonError({ code: -32002, message: `unknown service \`${p.service}\`` });
      if (!cur.on_demand_capable) {
        throw new DaemonError({ code: -32602, message: `${p.service} is a PHP pool; it starts and stops with the web server` });
      }
      const m = p.idle_minutes ?? cur.on_demand?.idle_minutes ?? 15;
      if (m < 1 || m > 1440) throw new DaemonError({ code: -32602, message: `idle_minutes must be 1-1440, not ${m}` });
      if (p.enabled) cur.on_demand = { idle_minutes: m, active: settings.front_proxy || !["nginx", "apache"].includes(cur.name) };
      else delete cur.on_demand;
      const running = cur.status === "running" || cur.status === "restarting";
      return setStatus(p.service, running ? cur.status : "stopped");
    },
    "services.set_version": (p) => {
      const cur = services.find((s) => s.name === p.service);
      const installed = modules.find((m) => m.id === cur?.module)?.installed ?? [];
      // Without a choice a database stays on the release of its data.
      const wanted = p.version ?? (cur?.name === "mariadb" ? cur.version : installed[0]);
      const version = installed.find((v) => v === wanted || v.startsWith(`${wanted}.`));
      if (!cur || !version) throw new DaemonError({ code: -32002, message: `unknown service \`${p.service}\`` });
      if (cur.name === "mariadb" && version < (cur.version ?? "")) {
        throw new DaemonError({
          code: -32602,
          message: `MariaDB ${version} cannot open the data folder: MariaDB ${cur.version} used it, and database files cannot go back to an older release`,
        });
      }
      cur.version = version;
      if (cur.data_version) cur.data_version = version;
      if (p.version) cur.chosen_version = p.version;
      else delete cur.chosen_version;
      return setStatus(p.service, cur.status);
    },
    "php.list": () => ({ versions: [structuredClone(php)] }),
    "php.set": async (p: PhpSetParams) => {
      const { php: _, extensions = {}, ...limits } = p;
      for (const [name, on] of Object.entries(extensions)) {
        let e = php.extensions.find((x) => x.name === name);
        if (!e) php.extensions.push((e = { name, on: false, installed: false }));
        // The download.
        if (on && !e.installed) await new Promise((r) => setTimeout(r, 1500));
        e.on = on;
        e.installed ||= on;
      }
      Object.assign(php, limits);
      return structuredClone(php);
    },
    "services.stop": (p) => setStatus(p.service, "stopped"),
    "services.restart": (p) => setStatus(p.service, "running"),
    "services.logs": (p) => ({
      lines: fakeLog(p.service, p.lines ?? 100).filter((l) => l.toLowerCase().includes(p.search?.toLowerCase() ?? "")),
    }),
    "sites.list": () => ({ sites: structuredClone(sites) }),
    "sites.detect": (p: { folder: string }) => {
      const folder = p.folder.replace(/[\\/]public[\\/]?$/, "");
      const name = folder.split(/[\\/]/).pop()?.toLowerCase().replace(/[^a-z0-9]+/g, "-");
      if (/next/.test(folder)) return { folder, root: folder, kind: "nextjs", label: "Next.js", php: false, port: 3000, name };
      return { folder, root: `${folder}\\public`, kind: "laravel", label: "Laravel", php: true, name };
    },
    "sites.add": addSite,
    "sites.templates": () => ({
      folder: "C:\\Users\\ana\\Sites",
      templates: [
        {
          id: "laravel",
          name: "Laravel",
          description: "A new Laravel app, made by Composer. Uses SQLite until you choose a database.",
          ...(modules.some((m) => m.tool === "composer" && m.installed.length) ? {} : { missing: ["composer"] }),
        },
        { id: "wordpress", name: "WordPress", description: "The newest WordPress with its own MariaDB database. Open the site to finish." },
        { id: "php", name: "Empty PHP", description: "One page in a public folder to start from." },
      ],
    }),
    "sites.create": (p: SiteCreateParams): SiteInfo =>
      addSite({ name: p.name, root: p.folder ?? "", php: p.php || "8.3", server: p.server }),
    "sites.update": (p) => {
      const site = sites.find((s) => s.name === p.name);
      if (!site) throw new DaemonError({ code: -32002, message: `no site named \`${p.name}\`` });
      if (p.domain !== undefined) {
        const domain = p.domain || `${site.name}.test`;
        if (!/\.(test|localhost)$/.test(domain)) {
          throw new DaemonError({ code: -32602, message: `invalid site: domain \`${domain}\` must be a lowercase host name ending in .test or .localhost` });
        }
        Object.assign(site, { domain, url: `http://${domain}/`, https_url: `https://${domain}/` });
      }
      if (p.root !== undefined) Object.assign(site, { root: p.root, folder: p.root, project: undefined });
      if (p.server !== undefined) site.server = p.server;
      if (p.proxy !== undefined) site.proxy = p.proxy;
      if (p.php) Object.assign(site, { php: p.php, php_version: `${p.php}.14`, pool: `php-${p.php}` });
      else if (p.php === "") {
        delete site.php;
        delete site.php_version;
        delete site.pool;
      }
      return structuredClone(site);
    },
    "sites.config": (p) => siteConfig(p.name),
    "sites.set_config": (p) => {
      const c = siteConfig(p.name);
      if (p.was !== undefined && p.was !== c.rules) {
        throw new DaemonError({ code: -32602, message: `the rules of \`${p.name}\` were changed elsewhere since you opened them` });
      }
      const bad = c.server === "nginx" ? p.rules.split("\n").findIndex((l: string) => /^[^#]*[^;{}\s]\s*$/.test(l)) : -1;
      if (bad >= 0) {
        const message = `nothing was changed: nginx refused the new config: nginx: [emerg] invalid number of arguments in ${c.path}:${bad + 1}`;
        throw new DaemonError({ code: -32003, message });
      }
      rules.set(c.path, p.rules.trim() ? `${p.rules.trimEnd()}\n` : "");
      return siteConfig(p.name);
    },
    "sites.set_routes": (p) => {
      const site = sites.find((s) => s.name === p.name);
      if (!site) throw new DaemonError({ code: -32002, message: `no site named \`${p.name}\`` });
      for (const r of p.routes ?? []) {
        if (!/^\/[A-Za-z0-9\/._~-]*$/.test(r.path)) {
          throw new DaemonError({ code: -32602, message: `invalid site: route path \`${r.path}\` must start with \`/\`` });
        }
      }
      site.routes = p.routes ?? [];
      return structuredClone(site);
    },
    "sites.remove": (p) => {
      const i = sites.findIndex((s) => s.name === p.name);
      if (i < 0) throw new DaemonError({ code: -32002, message: `no site \`${p.name}\`` });
      sites.splice(i, 1);
      return {};
    },
    "metrics.history": () => ({ interval_ms: 2000, samples: history }),
    "versions.installed": (p) => ({
      versions: modules
        .filter((m) => !p.tool || m.tool === p.tool)
        .flatMap((m) => m.installed.map((version) => ({ tool: m.tool, version, path: "" }))),
    }),
    "app.newest": () => ({ current: "0.3.0", newer: true, can_install: true, release: { version: "0.3.1", url: "https://env.javal.ge" } }),
    "app.update": async () => {
      await new Promise((r) => setTimeout(r, 2500));
      return { current: "0.3.0", newer: true, can_install: true, release: { version: "0.3.1", url: "https://env.javal.ge" } };
    },
    "versions.available": () => ({
      platform: "windows-x86_64",
      registry: "https://env.javal.ge/registry",
      serial: 42,
      tools: Object.entries(offered).map(([tool, versions]) => ({ tool, versions })),
    }),
    "versions.install": async (p) => {
      const m = moduleFor(p.tool);
      const version = (offered[p.tool] ?? []).find((v) => !p.version || v.startsWith(p.version));
      if (!version) throw new DaemonError({ code: -32002, message: `no ${p.tool} ${p.version ?? ""} in the registry` });
      await new Promise((r) => setTimeout(r, 1500));
      const downloaded = !m.installed.includes(version);
      if (downloaded) m.installed = [...m.installed, version].sort((a, b) => b.localeCompare(a, undefined, { numeric: true }));
      const turned_on = !m.enabled;
      if (turned_on) setModule(m.id, true);
      const minor = `php-${version.split(".", 2).join(".")}`;
      if (p.tool === "php" && !services.some((s) => s.name === minor)) services.push(service(minor, "stopped", version, []));
      return { tool: p.tool, version, path: "", downloaded, turned_on };
    },
    "versions.remove": (p) => {
      const m = moduleFor(p.tool);
      m.installed = m.installed.filter((v) => v !== p.version);
      return null;
    },
    "modules.list": () => ({ modules: structuredClone(modules) }),
    "modules.enable": (p) => setModule(p.module, true),
    "modules.disable": (p) => setModule(p.module, false),
    "db.credentials": (p) => creds(p.service),
    "db.set_password": (p) => {
      passwords[p.user ?? superuser(p.service)] = p.password;
      return creds(p.service, p.user);
    },
    "db.create": (p) => {
      if (!/^[a-z_][a-z0-9_]*$/.test(p.database)) {
        throw new DaemonError({ code: -32602, message: `\`${p.database}\` is not a valid database name` });
      }
      if (p.user) passwords[p.user] = p.password ?? "Gen3ratedPassw0rd";
      databases[p.service] = [...(databases[p.service] ?? []), { name: p.database, size_bytes: 0 }];
      return { ...creds(p.service, p.user), database: p.database };
    },
    "db.list": (p) => ({ databases: structuredClone(databases[p.service] ?? []) }),
    "db.export": async (p) => {
      await new Promise((r) => setTimeout(r, 1200));
      return { file: p.file, bytes: 5_400_000 };
    },
    "db.import": async (p) => {
      await new Promise((r) => setTimeout(r, 1200));
      return { database: p.database, created: false, tables: 12 };
    },
    "settings.get": () => structuredClone(settings),
    "settings.set": (p) => {
      if (typeof p.keep_databases_running === "boolean") settings.keep_databases_running = p.keep_databases_running;
      if (typeof p.front_proxy === "boolean") settings.front_proxy = p.front_proxy;
      if (typeof p.start_with_windows === "boolean") settings.start_with_windows = p.start_with_windows;
      return structuredClone(settings);
    },
    "proxy.status": () => ({
      enabled: settings.front_proxy,
      running: settings.front_proxy,
      http_port: settings.front_proxy ? 80 : undefined,
      https_port: settings.front_proxy ? 443 : undefined,
      routes: settings.front_proxy
        ? [
            { domain: "api.test", kind: "app", server: "app", port: 3000 },
            { domain: "blog.test", server: "nginx", port: 18080, paths: [{ path: "/socket", port: 6001 }] },
            { domain: "mailpit.test", kind: "web", server: "mailpit", port: 8025 },
            { domain: "phpmyadmin.test", server: "nginx", port: 18080 },
            { domain: "shop.test", server: "nginx", port: 18080 },
          ]
        : [],
    }),
    "tls.status": () => structuredClone(tls),
    "tls.trust": () => ((tls.trusted = true), (tls.exists = true), structuredClone(tls)),
    "tls.untrust": () => ((tls.trusted = false), structuredClone(tls)),
    "hosts.status": () => hostsStatus(),
    "hosts.sync": () => hostsStatus(),
    "helper.install": async () => {
      await new Promise((r) => setTimeout(r, 1000));
      helper = true;
      return hostsStatus();
    },
    "helper.uninstall": () => ((helper = false), hostsStatus()),
    "plugins.list": () => ({ plugins: structuredClone(installedPlugins) }),
    "plugins.available": () => ({ plugins: structuredClone(offeredPlugins) }),
    "plugins.install": async (p) => {
      await new Promise((r) => setTimeout(r, 900));
      return installPlugin(p.id);
    },
    "plugins.update": async (p) => {
      await new Promise((r) => setTimeout(r, 900));
      return installPlugin(p.id);
    },
    "plugins.remove": (p) => {
      const i = installedPlugins.findIndex((x) => x.id === p.id);
      if (i < 0) throw new DaemonError({ code: -32002, message: `plugin ${p.id} is not installed` });
      const [gone] = installedPlugins.splice(i, 1);
      const offer = offeredPlugins.find((x) => x.id === p.id);
      if (offer) (offer.installed_version = null), (offer.update = false);
      return gone;
    },
    "plugins.inspect_local": (p) => ({
      ...structuredClone(installedPlugins[0]),
      id: "dev.example.local",
      name: "Local plugin",
      version: "0.1.0",
      source: "local",
      description: `From ${p.path}`,
    }),
    "plugins.install_local": () => {
      throw new DaemonError({ code: -32602, message: "the mock cannot install folders" });
    },
    "plugins.sources.list": () => ({ sources: structuredClone(pluginSources) }),
    "plugins.sources.add": (p) => {
      if (!/^[0-9a-f]{64}$/i.test(p.key)) throw new DaemonError({ code: -32602, message: "key: not a valid public key" });
      pluginSources.push({ name: p.name ?? p.url.replace(/^https:\/\//, "").replace(/\/$/, ""), url: p.url, key: p.key, official: false });
      return { sources: structuredClone(pluginSources) };
    },
    "plugins.sources.remove": (p) => {
      const i = pluginSources.findIndex((s) => !s.official && (s.url === p.source || s.name === p.source));
      if (i < 0) throw new DaemonError({ code: -32002, message: `no user-added plugin source \`${p.source}\`` });
      pluginSources.splice(i, 1);
      return { sources: structuredClone(pluginSources) };
    },
    "modules.actions": (p) => ({ module: p.module, actions: structuredClone(pluginActions[p.module] ?? []) }),
    "modules.run_action": (p) => {
      const a = (pluginActions[p.module] ?? []).find((x) => x.id === p.action);
      if (!a) throw new DaemonError({ code: -32002, message: `no action \`${p.action}\`` });
      if (a.confirm && !p.confirmed) throw new DaemonError({ code: -32602, message: "asks for confirmation" });
      const output = a.id === "send-test" ? `sent to ${p.inputs.to ?? "dev@example.test"}\n` : "deleted 12 messages\n";
      return { module: p.module, action: a.id, ok: true, exit_code: 0, output, truncated: false, millis: 240 };
    },
    "modules.settings": (p) => ({ module: p.module, settings: structuredClone(pluginSettings[p.module] ?? []), restarted: [] }),
    "modules.set_settings": (p) => {
      const list = pluginSettings[p.module] ?? [];
      for (const s of list) if (s.key in p.values) s.value = p.values[s.key];
      return { module: p.module, settings: structuredClone(list), restarted: ["mailpit"] };
    },
  };

  return {
    async call<T>(method: string, params?: unknown): Promise<T> {
      await new Promise((r) => setTimeout(r, 120));
      const h = handlers[method];
      if (!h) throw new DaemonError({ code: -32601, message: `unknown method \`${method}\`` });
      return (await h(params ?? {})) as T;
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
    async pickDump() {
      return "C:\\dumps\\shop.sql";
    },
    async saveDump(name: string) {
      return `C:\\dumps\\${name}`;
    },
    async confirm(question: string) {
      return window.confirm(question);
    },
    async openUrl(url: string) {
      window.open(url, "_blank", "noreferrer");
    },
    async desktopTools() {
      return [
        { id: "folder", label: "Folder" },
        { id: "terminal", label: "Terminal" },
        { id: "vscode", label: "VS Code" },
        { id: "phpstorm", label: "PhpStorm" },
      ];
    },
    async openSite() {},
    async startDaemon() {},
    async restartDaemon() {},
    async onNotice() {
      return () => {};
    },
  };
}

function logLine(svc: string, at: number): string {
  const t = new Date(at).toISOString().replace("T", " ").slice(0, 19);
  if (svc === "mariadb") return `${t} 0 [Note] InnoDB: Buffer pool(s) load completed`;
  if (svc.startsWith("php-")) return `${t} [notice] fcgi: request served`;
  if (at % 60_000 < 5000) return `${t} [error] upstream timed out while reading response header, host: "shop.test"`;
  return `127.0.0.1 - - [${t}] "GET / HTTP/1.1" 200 615`;
}

function fakeLog(svc: string, n: number): string[] {
  const at = Date.now() - n * 5000;
  return Array.from({ length: Math.min(n, 40) }, (_, i) => logLine(svc, at + i * 5000));
}
