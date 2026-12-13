// Mirrors of the daemon's JSON-RPC types (crates/core/src/rpc.rs).

export type ServiceStatus = "stopped" | "running" | "stopping" | "restarting" | "failed";

export interface ServiceInfo {
  name: string;
  module: string;
  module_enabled: boolean;
  status: ServiceStatus;
  pid?: number;
  /** Unix seconds when the current process started. */
  since?: number;
  version?: string;
  ports: number[];
  message?: string;
  log: string;
}

export interface SiteInfo {
  name: string;
  domain: string;
  root: string;
  php?: string;
  php_version?: string;
  pool?: string;
  server: string;
  url: string;
  https_url: string;
  warnings?: string[];
  module?: string;
}

export interface SiteAddParams {
  name: string;
  root: string;
  domain?: string;
  php?: string;
  server?: string;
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
}

export interface HostsStatus {
  supported: boolean;
  helper: boolean;
  wanted: string[];
  mapped: string[];
  warnings?: string[];
}
