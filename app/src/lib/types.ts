// Mirrors of the daemon's JSON-RPC types (crates/core/src/rpc.rs).

/** `sleeping`: stopped, but its next request or connection starts it (on demand). */
export type ServiceStatus = "stopped" | "running" | "stopping" | "restarting" | "failed" | "sleeping";

export interface ServiceInfo {
  name: string;
  module: string;
  module_enabled: boolean;
  status: ServiceStatus;
  pid?: number;
  /** Unix seconds when the current process started. */
  since?: number;
  version?: string;
  /** Version the user chose, as written (`11.4`); without one the newest installed runs. */
  chosen_version?: string;
  /** Newest version that used a database's files; an older release is refused. */
  data_version?: string;
  ports: number[];
  message?: string;
  log: string;
  /** Set when it starts on its first request or connection and stops when idle. */
  on_demand?: OnDemandInfo;
  /** A web server or a service with a port: it can run on demand. */
  on_demand_capable?: boolean;
}

export interface OnDemandInfo {
  /** Minutes without use before it stops. */
  idle_minutes: number;
  /** False while nothing can wake it (module off, not installed, port taken, or no front proxy for a web server). */
  active: boolean;
}

/** Params of `services.set_on_demand`. */
export interface OnDemandParams {
  service: string;
  enabled: boolean;
  /** 1-1440; default 15, or the current value when already on. */
  idle_minutes?: number;
}

/** A path rule: `path` and everything below it go to `port` on 127.0.0.1. */
export interface PathRoute {
  path: string;
  port: number;
}

export interface SiteInfo {
  name: string;
  domain: string;
  /** Empty for an app site. */
  root: string;
  /** App site: the port on 127.0.0.1 the front proxy sends it to. */
  proxy?: number;
  routes?: PathRoute[];
  php?: string;
  php_version?: string;
  pool?: string;
  server: string;
  url: string;
  https_url: string;
  warnings?: string[];
  module?: string;
  /** The project's own folder; left out for an app site. */
  folder?: string;
  /** What the project is ("Laravel"), if recognised. */
  project?: string;
}

/** What `sites.detect` finds in a folder. */
export interface SiteDetected {
  folder: string;
  /** Folder to serve. */
  root: string;
  kind?: string;
  label?: string;
  php: boolean;
  /** It runs its own dev server on this port. */
  port?: number;
  /** A site name made from the folder's. */
  name?: string;
}

/** What `sites.config` returns: a site's web server config. */
export interface SiteConfig {
  name: string;
  server: string;
  /** The user's own rules. */
  rules: string;
  /** The file they are kept in. */
  path: string;
  /** The whole file, empty before the server's first start. */
  file: string;
  warnings?: string[];
}

/** A program that opens a site's folder: the file manager, a terminal, an editor. */
export interface DesktopTool {
  id: string;
  label: string;
}

/** What `sites.templates` returns. */
export interface SiteTemplates {
  templates: SiteTemplate[];
  /** Where new projects go unless the user says. */
  folder: string;
}

export interface SiteTemplate {
  id: string;
  name: string;
  description: string;
  /** Tools to install first. */
  missing?: string[];
}

export interface SiteCreateParams {
  name: string;
  template: string;
  /** The project's new folder. */
  folder?: string;
  php?: string;
  server?: string;
}

export interface SiteAddParams {
  name: string;
  /** Empty for an app site (`proxy`). */
  root: string;
  proxy?: number;
  /** Left out, a replaced site keeps its path rules. */
  routes?: PathRoute[];
  domain?: string;
  php?: string;
  server?: string;
}

/** Params of `sites.update`: what is left out stays as it is. */
export interface SiteUpdateParams {
  name: string;
  root?: string;
  /** Empty: back to `<name>.test`. */
  domain?: string;
  /** Empty: static files only. */
  php?: string;
  server?: string;
  proxy?: number;
}

export interface MetricSample {
  service: string;
  /** Unix milliseconds. */
  at: number;
  cpu_percent: number;
  memory_bytes: number;
  processes: number;
}

export interface StatusResult {
  version: string;
  pid: number;
  uptime_secs: number;
  endpoint: string;
  data_dir: string;
}

export interface InstalledVersion {
  tool: string;
  version: string;
  path: string;
}

export type DaemonEvent =
  | { topic: "service"; service: ServiceInfo }
  | { topic: "metrics"; samples: MetricSample[] }
  | { topic: "log"; service: string; lines: string[] }
  | { topic: "lagged"; of: string };

/** Error as the app's Rust side reports it. */
export interface RpcFailure {
  code: number;
  message: string;
}

export const METRICS_INTERVAL_MS = 2000;

export interface ModuleInfo {
  id: string;
  name: string;
  tool: string;
  /** `language`, `web-server`, `database`, `web-app`, `tool`, `cache`, `mail`,
   * `storage`, `search`, `queue` or `other`. */
  category: string;
  description: string;
  enabled: boolean;
  binaries: string[];
  /** Installed versions, highest first. */
  installed: string[];
  /** Comes from a plugin rather than this build. */
  plugin?: boolean;
  /** Web pages its services serve, reached through the front proxy. */
  web?: WebPage[];
}

export interface WebPage {
  domain: string;
  url: string;
  service: string;
  port: number;
  label?: string;
  /** Why its name does not reach it right now. */
  problem?: string;
}

/** Limits and extensions of one PHP minor version. */
export interface PhpInfo {
  /** Minor version, `8.4`. */
  php: string;
  version: string;
  memory_mb: number;
  upload_mb: number;
  /** 0 for no limit. */
  max_seconds: number;
  extensions: PhpExtension[];
  /** The user's own `php.ini` lines, which win over these settings. */
  custom_ini: string;
  /** What went wrong after the settings were saved. */
  message?: string;
}

export interface PhpExtension {
  name: string;
  on: boolean;
  /** Turning on one that is not installed downloads it first. */
  installed: boolean;
}

export interface PhpResult {
  versions: PhpInfo[];
}

export interface PhpSetParams {
  php: string;
  memory_mb?: number;
  upload_mb?: number;
  max_seconds?: number;
  extensions?: Record<string, boolean>;
}

export interface AvailableTool {
  tool: string;
  /** Highest first. */
  versions: string[];
}

export interface AvailableResult {
  platform: string;
  registry: string;
  serial: number;
  tools: AvailableTool[];
}

export interface InstallResult extends InstalledVersion {
  downloaded: boolean;
  /** Its module was off and is on now. */
  turned_on?: boolean;
}

export interface DbCredentials {
  service: string;
  host: string;
  port: number;
  user: string;
  password?: string;
  database?: string;
  url: string;
  note?: string;
}

export interface DbInfo {
  name: string;
  size_bytes: number;
}

export interface DbListResult {
  databases: DbInfo[];
}

export interface DbExported {
  file: string;
  bytes: number;
}

export interface DbImported {
  database: string;
  /** The database did not exist before. */
  created: boolean;
  /** Tables in the database now. */
  tables: number;
}

export interface TlsStatus {
  ca_cert: string;
  exists: boolean;
  fingerprint?: string;
  /** Unix seconds. */
  expires?: number;
  trusted?: boolean;
  permitted: string[];
  warnings?: string[];
}

/** Global settings (`settings.get` / `settings.set`). */
export interface Settings {
  keep_databases_running: boolean;
  /** Front proxy on 80/443 in front of Nginx and Apache. */
  front_proxy: boolean;
  /** Missing where the system does not offer it. */
  start_with_windows?: boolean;
  /** From `settings.set`: saved, but applying it hit these problems. */
  warnings?: string[];
}

/** One name the front proxy forwards (`proxy.status`). */
export interface ProxyRoute {
  domain: string;
  /** `site`, `app` or `web`. */
  kind?: string;
  /** `nginx`, `apache`, a web page's service, or `app`. */
  server: string;
  /** Port it goes to; absent while that server or service is not running. */
  port?: number;
  paths?: PathRoute[];
  /** Runs on demand and is stopped now; the first request starts it. */
  sleeping?: boolean;
}

export interface ProxyStatus {
  enabled: boolean;
  running: boolean;
  http_port?: number;
  https_port?: number;
  routes: ProxyRoute[];
  warnings?: string[];
}

export interface HostsStatus {
  supported: boolean;
  helper: boolean;
  wanted: string[];
  mapped: string[];
  warnings?: string[];
}

/** What a plugin will do on this computer, shown before it is installed. */
export interface PluginPermissions {
  /** Commands the user can run on demand, by id. */
  actions?: string[];
  ports: number[];
  binaries: string[];
  services: string[];
  keeps_running: boolean;
  setup_steps: number;
  /** Names its web pages get through the front proxy. */
  web?: string[];
  /** Hooks its own sandboxed code runs for. */
  code?: string[];
  /** Programs that code may run. */
  code_programs?: string[];
  /** That code may connect to the plugin's own ports. */
  code_connects?: boolean;
}

/** An installed plugin (`plugins.list`). */
export interface PluginInfo {
  id: string;
  name: string;
  version: string | null;
  author: string | null;
  license: string | null;
  description: string;
  homepage: string | null;
  /** `official`, `local`, or the base URL of a user-added source. */
  source: string;
  enabled: boolean;
  /** Why it does not load, when it does not. */
  error: string | null;
  permissions: PluginPermissions;
  warnings?: string[];
}

/** The newest Javal Env (`app.newest`). */
export interface NewestResult {
  current: string;
  newer: boolean;
  /** Whether `app.update` can install it here. */
  can_install?: boolean;
  release?: { version: string; url: string };
}

/** A plugin a registry offers (`plugins.available`). */
export interface AvailablePlugin {
  id: string;
  name: string;
  version: string;
  description: string;
  author: string | null;
  license: string | null;
  homepage: string | null;
  category: string | null;
  /** Source display name (`official` for the official registry). */
  source: string;
  source_url: string;
  official: boolean;
  permissions: PluginPermissions;
  installed_version: string | null;
  update: boolean;
}

export interface PluginsAvailableResult {
  plugins: AvailablePlugin[];
  problems?: string[];
}

export interface PluginSourceInfo {
  name: string;
  url: string;
  /** Empty for the official registry (its keys are built in). */
  key: string;
  official: boolean;
}

export type ScalarSetting = number | boolean | string;
/** A list setting holds records with the list's fields. */
export type SettingValue = ScalarSetting | Record<string, ScalarSetting>[];

export interface SettingInfo {
  key: string;
  /** `port`, `int`, `bool`, `string`, `secret`, `choice` or `list`. */
  kind: string;
  label: string;
  description: string;
  default: SettingValue;
  value: SettingValue;
  min: number | null;
  max: number | null;
  choices: string[];
  /** Text that may not be empty (list fields). */
  required?: boolean;
  /** For a list: each item's fields. */
  fields?: SettingInfo[];
  /** For a list: the field no two items may share. */
  unique?: string | null;
  /** For a list: most items. */
  max_items?: number | null;
}

export interface ModuleSettings {
  module: string;
  settings: SettingInfo[];
  restarted: string[];
  problems?: string[];
}

/** One action of a module (`modules.actions`). */
export interface ActionInfo {
  id: string;
  label: string;
  description: string;
  inputs: SettingInfo[];
  /** Question to ask before running. */
  confirm: string | null;
  service: string | null;
  requires_running: boolean;
  requires_stopped?: boolean;
}

export interface ModuleActions {
  module: string;
  actions: ActionInfo[];
}

export interface ActionResult {
  module: string;
  action: string;
  ok: boolean;
  exit_code: number | null;
  output: string;
  truncated: boolean;
  millis: number;
}
