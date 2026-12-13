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
