// The one way the UI talks to the daemon: through the app's Rust side,
// which holds the connections. Outside the app (`pnpm dev` in a browser) a
// fake daemon answers instead, so the UI can be worked on without Windows.

import type { DaemonEvent, DesktopTool, RpcFailure } from "./types";

export interface Connection {
  connected: boolean;
  error?: string | null;
  /** Version of the daemon, when it is not this app's. */
  other_version?: string;
}

export interface Notice {
  kind: "ok" | "error";
  text: string;
}

export interface LogBatch {
  service: string;
  lines: string[];
}

export interface Transport {
  call<T>(method: string, params?: unknown): Promise<T>;
  onEvent(handler: (ev: DaemonEvent) => void): Promise<() => void>;
  onConnection(handler: (c: Connection) => void): Promise<() => void>;
  /**
   * Last `lines` lines of a log, then new ones as written. `onError` gets
   * the reason when the daemon refuses the log (no such service any more).
   */
  followLog(
    service: string,
    lines: number,
    handler: (b: LogBatch) => void,
    onError: (message: string) => void,
  ): Promise<() => void>;
  pickFolder(): Promise<string | null>;
  /** Choose an SQL dump to read. */
  pickDump(): Promise<string | null>;
  /** Choose where to write an SQL dump; asks before a file is replaced. */
  saveDump(name: string): Promise<string | null>;
  /** Ask a yes or no question. */
  confirm(question: string): Promise<boolean>;
  /** Open a local site in the default browser. */
  openUrl(url: string): Promise<void>;
  /** Programs on this computer that can open a site's folder. */
  desktopTools(): Promise<DesktopTool[]>;
  /** Open the project folder of site `name` with one of them. */
  openSite(name: string, tool: string): Promise<void>;
  /** Start the daemon after it was stopped. */
  startDaemon(): Promise<void>;
  /** Replace a daemon of another version with this app's. */
  restartDaemon(): Promise<void>;
  /** Messages from the app itself, such as a failed tray action. */
  onNotice(handler: (n: Notice) => void): Promise<() => void>;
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

const DUMPS = [{ name: "SQL dump", extensions: ["sql", "gz"] }];

async function tauriTransport(): Promise<Transport> {
  const { invoke } = await import("@tauri-apps/api/core");
  const { listen } = await import("@tauri-apps/api/event");
  const command = async <T>(name: string, args?: Record<string, unknown>): Promise<T> => {
    try {
      return await invoke<T>(name, args);
    } catch (e) {
      const f = e as Partial<RpcFailure>;
      throw new DaemonError({ code: f.code ?? -1, message: f.message ?? String(e) });
    }
  };
  const call = <T>(method: string, params?: unknown): Promise<T> =>
    command<T>("rpc", { method, params: params ?? null });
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
    async followLog(service, lines, h, onError) {
      const stopLines = await listen<LogBatch>("daemon://log", (e) => {
        if (e.payload.service === service) h(e.payload);
      });
      const stopErrors = await listen<{ service: string; message: string }>(
        "daemon://log-error",
        (e) => {
          if (e.payload.service === service) onError(e.payload.message);
        },
      );
      const id = await invoke<number>("follow_log", { service, lines });
      return () => {
        stopLines();
        stopErrors();
        // Ends this follow only; a newer one of the same log keeps running.
        void invoke("unfollow_log", { service, id });
      };
    },
    async onNotice(h) {
      const stop = await listen<Notice>("app://notice", (e) => h(e.payload));
      // One from before this page loaded.
      const now = await invoke<Notice | null>("take_notice");
      if (now) h(now);
      return stop;
    },
    async openUrl(url) {
      await invoke("open_url", { url });
    },
    desktopTools: () => command<DesktopTool[]>("desktop_tools"),
    openSite: (name, tool) => command<void>("open_site", { name, tool }),
    startDaemon: () => command<void>("start_daemon"),
    restartDaemon: () => command<void>("restart_daemon"),
    async pickFolder() {
      const { open } = await import("@tauri-apps/plugin-dialog");
      const picked = await open({ directory: true, multiple: false });
      return typeof picked === "string" ? picked : null;
    },
    async pickDump() {
      const { open } = await import("@tauri-apps/plugin-dialog");
      return open({ multiple: false, filters: DUMPS });
    },
    async saveDump(name) {
      const { save } = await import("@tauri-apps/plugin-dialog");
      return save({ defaultPath: name, filters: DUMPS });
    },
    async confirm(question) {
      const { confirm } = await import("@tauri-apps/plugin-dialog");
      return confirm(question, { title: "Javal Env", kind: "warning" });
    },
  };
}

let transport: Promise<Transport> | null = null;

export function daemon(): Promise<Transport> {
  transport ??= inTauri() ? tauriTransport() : import("./mock").then((m) => m.mockTransport());
  return transport;
}

/**
 * Ask before something that cannot be undone. Never `window.confirm`: in the
 * app it answers with a promise, which counts as yes.
 */
export async function confirmed(question: string): Promise<boolean> {
  return (await daemon()).confirm(question);
}
