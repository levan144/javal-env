<script lang="ts">
  import { Database, Globe, Info, Lock, Network, Palette, ShieldCheck, TriangleAlert } from "@lucide/svelte";
  import Secret from "../lib/components/Secret.svelte";
  import { daemon } from "../lib/daemon";
  import { duration } from "../lib/format";
  import { errorText, toast } from "../lib/state.svelte";
  import { savedTheme, setTheme, type Theme } from "../lib/theme";
  import type { HostsStatus, ProxyStatus, Settings, StatusResult, TlsStatus } from "../lib/types";

  let theme = $state<Theme>(savedTheme());
  let status = $state<StatusResult | null>(null);
  let tls = $state<TlsStatus | null>(null);
  let hosts = $state<HostsStatus | null>(null);
  let settings = $state<Settings | null>(null);
  let proxy = $state<ProxyStatus | null>(null);
  let errors = $state<Record<string, string | null>>({});
  let busy = $state<string | null>(null);

  async function get<T>(key: string, method: string): Promise<T | null> {
    try {
      const d = await daemon();
      const r = await d.call<T>(method);
      errors[key] = null;
      return r;
    } catch (e) {
      errors[key] = errorText(e);
      return null;
    }
  }

  $effect(() => {
    void get<StatusResult>("status", "daemon.status").then((r) => (status = r));
    void get<TlsStatus>("tls", "tls.status").then((r) => (tls = r));
    void get<HostsStatus>("hosts", "hosts.status").then((r) => (hosts = r));
    void get<Settings>("settings", "settings.get").then((r) => (settings = r));
    void get<ProxyStatus>("proxy", "proxy.status").then((r) => (proxy = r));
  });

  async function setFrontProxy(on: boolean) {
    busy = "settings.set";
    try {
      const d = await daemon();
      settings = await d.call<Settings>("settings.set", { front_proxy: on });
      toast("ok", on ? "Front proxy on: sites use ports 80 and 443" : "Front proxy off: each web server uses its own ports");
      for (const w of settings.warnings ?? []) toast("error", w);
    } catch (e) {
      toast("error", `Saving the setting: ${errorText(e)}`);
      // Show what was saved, whatever went wrong after.
      settings = (await get<Settings>("settings", "settings.get")) ?? settings;
    } finally {
      busy = null;
      proxy = await get<ProxyStatus>("proxy", "proxy.status");
    }
  }

  async function setKeepDatabases(on: boolean) {
    busy = "settings.set";
    try {
      const d = await daemon();
      settings = await d.call<Settings>("settings.set", { keep_databases_running: on });
      toast("ok", on ? "Databases keep running after exit" : "Exiting stops every service");
    } catch (e) {
      toast("error", `Saving the setting: ${errorText(e)}`);
    } finally {
      busy = null;
    }
  }

  async function act<T>(label: string, method: string, done: (r: T) => void, ok: string) {
    busy = method;
    try {
      const d = await daemon();
      const r = await d.call<T>(method);
      done(r);
      toast("ok", ok);
      const w = (r as { warnings?: string[] }).warnings ?? [];
      for (const x of w) toast("error", x);
    } catch (e) {
      toast("error", `${label}: ${errorText(e)}`);
    } finally {
      busy = null;
    }
  }

  const trust = () => act<TlsStatus>("Trusting the local CA", "tls.trust", (r) => (tls = r), "Browsers now trust your .test sites");
  const untrust = () => {
    if (!confirm("Remove the local CA from the trust store? HTTPS sites will show certificate warnings.")) return;
    void act<TlsStatus>("Removing the local CA", "tls.untrust", (r) => (tls = r), "Local CA removed from the trust store");
  };
  const installHelper = () =>
    act<HostsStatus>("Installing the helper", "helper.install", (r) => (hosts = r), "Site names now resolve on this computer");
  const removeHelper = () => {
    if (!confirm("Remove the helper? Your .test names stop resolving and their hosts entries are removed.")) return;
    void act<HostsStatus>("Removing the helper", "helper.uninstall", (r) => (hosts = r), "Helper removed");
  };
  const syncHosts = () => act<HostsStatus>("Updating site names", "hosts.sync", (r) => (hosts = r), "Site names updated");

  const missing = $derived(hosts ? hosts.wanted.filter((n) => !hosts!.mapped.includes(n)) : []);

  function expires(secs?: number): string {
    return secs ? new Date(secs * 1000).toLocaleDateString() : "unknown";
  }
</script>

<div class="flex max-w-3xl flex-col gap-4 p-6">
  <header>
    <h1 class="text-lg font-semibold">Settings</h1>
    <p class="text-[13px] text-muted">HTTPS, site names, what happens on exit and how the app looks.</p>
  </header>

  <section class="card px-4 py-3" aria-labelledby="s-https">
    <h2 id="s-https" class="flex items-center gap-2 text-[13px] font-semibold"><Lock class="size-4 text-muted" /> HTTPS</h2>
    <p class="mt-1 text-xs text-muted">
      A local certificate authority signs your sites. It can only sign .test and .localhost names, so
      trusting it is safe.
    </p>
    {#if errors.tls}<p class="selectable mt-2 text-xs text-err">{errors.tls}</p>{/if}
    {#if tls}
      <div class="mt-3 grid grid-cols-[8rem_1fr] items-center gap-x-4 gap-y-1.5 text-[13px]">
        <span class="text-muted">Trusted</span>
        <span>
          {#if tls.trusted === true}<span class="text-ok">Yes</span>
          {:else if tls.trusted === false}<span class="text-warn">No</span>
          {:else}<span class="text-muted">Add it to your browser by hand (see the certificate file)</span>{/if}
        </span>
        {#if tls.exists}
          <span class="text-muted">Certificate</span><Secret value={tls.ca_cert} label="Certificate path" hidden={false} />
          {#if tls.fingerprint}<span class="text-muted">Fingerprint</span><Secret value={tls.fingerprint} label="Fingerprint" hidden={false} />{/if}
          <span class="text-muted">Expires</span><span>{expires(tls.expires)}</span>
        {:else}
          <span class="text-muted">Certificate</span><span class="text-muted">Created on first use</span>
        {/if}
      </div>
      {#each tls.warnings ?? [] as w (w)}
        <p class="mt-2 flex items-center gap-1 text-xs text-warn"><TriangleAlert class="size-3.5" /> {w}</p>
      {/each}
      <div class="mt-3 flex gap-2">
        {#if tls.trusted !== true}
          <button class="btn btn-primary" disabled={busy !== null} onclick={trust}><ShieldCheck class="size-4" /> Trust certificate</button>
        {/if}
        {#if tls.trusted === true}
          <button class="btn" disabled={busy !== null} onclick={untrust}>Remove trust</button>
        {/if}
      </div>
    {/if}
  </section>

  <section class="card px-4 py-3" aria-labelledby="s-hosts">
    <h2 id="s-hosts" class="flex items-center gap-2 text-[13px] font-semibold"><Globe class="size-4 text-muted" /> Site names</h2>
    <p class="mt-1 text-xs text-muted">
      A small helper service points your site names at this computer. It only ever writes .test and
      .localhost names, and Windows asks once for permission to install it.
    </p>
    {#if errors.hosts}<p class="selectable mt-2 text-xs text-err">{errors.hosts}</p>{/if}
    {#if hosts}
      {#if !hosts.supported}
        <p class="mt-2 text-xs text-muted">
          Not available on this system yet. Add these lines to your hosts file:
        </p>
        <pre class="selectable mt-1 rounded bg-panel-2 px-2 py-1 text-xs">{hosts.wanted.map((n) => `127.0.0.1 ${n}`).join("\n") || "(no sites yet)"}</pre>
      {:else}
        <div class="mt-3 grid grid-cols-[8rem_1fr] gap-x-4 gap-y-1.5 text-[13px]">
          <span class="text-muted">Helper</span>
          <span class={hosts.helper ? "text-ok" : "text-warn"}>{hosts.helper ? "Running" : "Not installed"}</span>
          <span class="text-muted">Names</span>
          <span>
            {hosts.mapped.length} of {hosts.wanted.length} resolve
            {#if missing.length > 0}<span class="text-warn"> (missing: {missing.join(", ")})</span>{/if}
          </span>
        </div>
        <div class="mt-3 flex gap-2">
          {#if hosts.helper}
            <button class="btn" disabled={busy !== null} onclick={syncHosts}>Update now</button>
            <button class="btn" disabled={busy !== null} onclick={removeHelper}>Remove helper</button>
          {:else}
            <button class="btn btn-primary" disabled={busy !== null} onclick={installHelper}>Install helper</button>
          {/if}
        </div>
      {/if}
      {#each hosts.warnings ?? [] as w (w)}
        <p class="mt-2 flex items-center gap-1 text-xs text-warn"><TriangleAlert class="size-3.5" /> {w}</p>
      {/each}
    {/if}
  </section>

  <section class="card px-4 py-3" aria-labelledby="s-proxy">
    <h2 id="s-proxy" class="flex items-center gap-2 text-[13px] font-semibold"><Network class="size-4 text-muted" /> Front proxy</h2>
    {#if settings}
      <label class="mt-3 flex cursor-pointer items-center justify-between gap-4 text-[13px]">
        <span>
          Serve every site on ports 80 and 443
          <span class="block text-xs text-muted">
            A small proxy takes ports 80 and 443 and passes each site to Nginx or Apache, so Apache sites need no
            :8080. Turning it off gives Nginx 80/443 and Apache 8080/8443. Running web servers restart.
          </span>
        </span>
        <input
          type="checkbox"
          role="switch"
          class="peer sr-only"
          checked={settings.front_proxy}
          disabled={busy !== null}
          onchange={(e) => {
            const on = e.currentTarget.checked;
            e.currentTarget.checked = settings!.front_proxy;
            void setFrontProxy(on);
          }}
        />
        <span
          class="relative h-5 w-9 shrink-0 rounded-full bg-line transition-colors peer-checked:bg-accent
            peer-focus-visible:ring-2 peer-focus-visible:ring-accent peer-disabled:opacity-50
            after:absolute after:top-0.5 after:left-0.5 after:size-4 after:rounded-full after:bg-white
            after:shadow after:transition-transform peer-checked:after:translate-x-4"
        ></span>
      </label>
    {/if}
    {#if errors.proxy}<p class="selectable mt-2 text-xs text-err">{errors.proxy}</p>{/if}
    {#if proxy?.enabled}
      <p class="mt-2 text-xs text-muted">
        {#if proxy.running}
          Running on port {proxy.http_port}{#if proxy.https_port}&nbsp;and {proxy.https_port}{/if}, for
          {proxy.routes.length} name{proxy.routes.length === 1 ? "" : "s"}.
        {:else}
          Starts with Nginx, Apache or a service with a web page, or when a site has a proxy port or path rules.
        {/if}
      </p>
      {#each proxy.warnings ?? [] as w (w)}
        <p class="mt-1 flex items-center gap-1 text-xs text-warn"><TriangleAlert class="size-3.5" /> {w}</p>
      {/each}
    {/if}
  </section>

  <section class="card px-4 py-3" aria-labelledby="s-services">
    <h2 id="s-services" class="flex items-center gap-2 text-[13px] font-semibold"><Database class="size-4 text-muted" /> On exit</h2>
    {#if errors.settings}<p class="selectable mt-2 text-xs text-err">{errors.settings}</p>{/if}
    {#if settings}
      <label class="mt-3 flex cursor-pointer items-center justify-between gap-4 text-[13px]">
        <span>
          Keep databases running after exit
          <span class="block text-xs text-muted">
            When off, quitting Javal Env stops every service. When on, MariaDB and PostgreSQL keep running
            and are taken over the next time Javal Env starts.
          </span>
        </span>
        <input
          type="checkbox"
          role="switch"
          class="peer sr-only"
          checked={settings.keep_databases_running}
          disabled={busy !== null}
          onchange={(e) => {
            const on = e.currentTarget.checked;
            // Show the saved state until the daemon has answered.
            e.currentTarget.checked = settings!.keep_databases_running;
            void setKeepDatabases(on);
          }}
        />
        <span
          class="relative h-5 w-9 shrink-0 rounded-full bg-line transition-colors peer-checked:bg-accent
            peer-focus-visible:ring-2 peer-focus-visible:ring-accent peer-disabled:opacity-50
            after:absolute after:top-0.5 after:left-0.5 after:size-4 after:rounded-full after:bg-white
            after:shadow after:transition-transform peer-checked:after:translate-x-4"
        ></span>
      </label>
    {/if}
  </section>

  <section class="card px-4 py-3" aria-labelledby="s-look">
    <h2 id="s-look" class="flex items-center gap-2 text-[13px] font-semibold"><Palette class="size-4 text-muted" /> Appearance</h2>
    <div class="mt-3 flex gap-2" role="radiogroup" aria-label="Theme">
      {#each [["system", "System"], ["light", "Light"], ["dark", "Dark"]] as [id, label] (id)}
        <label class="btn cursor-pointer has-checked:border-accent has-checked:text-accent">
          <input
            type="radio"
            class="sr-only"
            name="theme"
            value={id}
            checked={theme === id}
            onchange={() => {
              theme = id as Theme;
              setTheme(theme);
            }}
          />
          {label}
        </label>
      {/each}
    </div>
    <p class="mt-2 text-xs text-muted">On Windows and macOS closing the window keeps Javal Env in the tray; quit from the tray
      menu. On Linux closing the window quits. Quitting stops services as set under "On exit".</p>
  </section>

  <section class="card px-4 py-3" aria-labelledby="s-about">
    <h2 id="s-about" class="flex items-center gap-2 text-[13px] font-semibold"><Info class="size-4 text-muted" /> Background service</h2>
    {#if errors.status}<p class="selectable mt-2 text-xs text-err">{errors.status}</p>{/if}
    {#if status}
      <div class="mt-3 grid grid-cols-[8rem_1fr] items-center gap-x-4 gap-y-1.5 text-[13px]">
        <span class="text-muted">Version</span><span>{status.version}</span>
        <span class="text-muted">Running for</span><span>{duration(status.uptime_secs)} (process {status.pid})</span>
        <span class="text-muted">Data folder</span><Secret value={status.data_dir} label="Data folder" hidden={false} />
        <span class="text-muted">Endpoint</span><Secret value={status.endpoint} label="Endpoint" hidden={false} />
      </div>
    {/if}
  </section>
</div>
