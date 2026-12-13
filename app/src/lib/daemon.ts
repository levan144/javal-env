// The one way the UI talks to the daemon: through the app's Rust side,
// which holds the connections. Outside the app (`pnpm dev` in a browser) a
// fake daemon answers instead, so the UI can be worked on without Windows.

import type { DaemonEvent, RpcFailure } from "./types";

export interface Connection {
  connected: boolean;
  error?: string | null;
}

export interface LogBatch {
  service: string;
  lines: string[];
}

export interface Transport {
  call<T>(method: string, params?: unknown): Promise<T>;
  onEvent(handler: (ev: DaemonEvent) => void): Promise<() => void>;
  onConnection(handler: (c: Connection) => void): Promise<() => void>;
  /** Last `lines` lines of a log, then new ones as written. */
  followLog(service: string, lines: number, handler: (b: LogBatch) => void): Promise<() => void>;
  pickFolder(): Promise<string | null>;
}

export class DaemonError extends Error {
  readonly code: number;
  constructor(f: RpcFailure) {
    super(f.message);
    this.code = f.code;
  }
}

function inTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

async function tauriTransport(): Promise<Transport> {
  const { invoke } = await import("@tauri-apps/api/core");
  const { listen } = await import("@tauri-apps/api/event");
  const call = async <T>(method: string, params?: unknown): Promise<T> => {
    try {
      return await invoke<T>("rpc", { method, params: params ?? null });
    } catch (e) {
      const f = e as Partial<RpcFailure>;
      throw new DaemonError({ code: f.code ?? -1, message: f.message ?? String(e) });
    }
  };
  return {
    call,
    onEvent: (h) => listen<DaemonEvent>("daemon://event", (e) => h(e.payload)),
    async onConnection(h) {
      const stop = await listen<Connection>("daemon://connection", (e) => h(e.payload));
      // The state may have been set before this page loaded.
      const now = await invoke<Connection | null>("connection_state");
      if (now) h(now);
      return stop;
    },
    async followLog(service, lines, h) {
      const stop = await listen<LogBatch>("daemon://log", (e) => {
        if (e.payload.service === service) h(e.payload);
      });
      await invoke("follow_log", { service, lines });
      return () => {
        stop();
        void invoke("unfollow_log", { service });
      };
    },
    async pickFolder() {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const picked = await open({ directory: true, multiple: false });
      return typeof picked === "string" ? picked : null;
    },
  };
}

let transport: Promise<Transport> | null = null;

export function daemon(): Promise<Transport> {
  transport ??= inTauri() ? tauriTransport() : import("./mock").then((m) => m.mockTransport());
  return transport;
}
