<script lang="ts">
  import { ExternalLink, FolderOpen, Lock, Plus, Route as RouteIcon, Trash2, TriangleAlert, X } from "@lucide/svelte";
  import { daemon } from "../lib/daemon";
  import { href, type Route } from "../lib/route";
  import { app, errorText, refreshSites, toast } from "../lib/state.svelte";
  import type { InstalledVersion, PathRoute, SiteAddParams, SiteInfo } from "../lib/types";

  let { route }: { route: Route } = $props();
  /** `#/sites/new` opens the form, so any button in the app can. */
  const adding = $derived(route.detail === "new");
  let saving = $state(false);
  let formError = $state<string | null>(null);
  let phpVersions = $state<string[]>([]);
  const form = $state({ kind: "folder" as "folder" | "app", name: "", root: "", php: "", server: "nginx", domain: "", port: "" });
  /** Site whose path rules are open, and the rule being added. */
  let routesOf = $state<string | null>(null);
  const routeForm = $state({ path: "", port: "" });

  /** A TCP port the user typed, or null. */
  function port(text: string): number | null {
    const n = Number(text.trim());
    return Number.isInteger(n) && n > 0 && n < 65536 ? n : null;
  }
  const formReady = $derived(
    !!form.name && (form.kind === "folder" ? !!form.root : port(form.port) !== null),
  );

  /** Site names the daemon accepts: lowercase letters, digits and `-`. */
  const NAME = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
  const nameOk = $derived(form.name === "" || NAME.test(form.name));

  $effect(() => {
    if (adding) void openForm();
  });

  /** Close the form, unless the user has already gone elsewhere. */
  function close() {
    if (adding) location.hash = href("sites");
  }

  async function openForm() {
    formError = null;
    try {
      const d = await daemon();
      const r = await d.call<{ versions: InstalledVersion[] }>("versions.installed", { tool: "php" });
      // One entry per minor, newest first, as sites ask for `8.3`.
      const minors = new Set(r.versions.map((v) => v.version.split(".").slice(0, 2).join(".")));
      phpVersions = [...minors].sort((a, b) => b.localeCompare(a, undefined, { numeric: true }));
      if (!form.php && phpVersions[0]) form.php = phpVersions[0];
    } catch {
      phpVersions = [];
    }
  }

  async function pick() {
    const d = await daemon();
    const dir = await d.pickFolder();
    if (!dir) return;
    form.root = dir;
    if (!form.name) {
      const base = dir.split(/[\\/]/).filter(Boolean).pop() ?? "";
      const guess = base.toLowerCase().replace(/[^a-z0-9-]+/g, "-").replace(/^-+|-+$/g, "");
      if (NAME.test(guess)) form.name = guess;
    }
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    saving = true;
    formError = null;
    // Adding again replaces a site; the daemon keeps its path rules.
    const params: SiteAddParams =
      form.kind === "app"
        ? { name: form.name, root: "", proxy: port(form.port) ?? undefined }
        : { name: form.name, root: form.root, server: form.server };
    if (form.kind === "folder" && form.php) params.php = form.php;
    if (form.domain.trim()) params.domain = form.domain.trim();
    try {
      const d = await daemon();
      const site = await d.call<SiteInfo>("sites.add", params);
      await refreshSites();
      toast("ok", `${site.domain} is ready`);
      for (const w of site.warnings ?? []) toast("error", w);
      close();
      Object.assign(form, { name: "", root: "", domain: "", port: "" });
    } catch (err) {
      formError = errorText(err);
    } finally {
      saving = false;
    }
  }

  async function setRoutes(site: SiteInfo, routes: PathRoute[]) {
    try {
      const d = await daemon();
      const r = await d.call<SiteInfo>("sites.set_routes", { name: site.name, routes });
      await refreshSites();
      for (const w of r.warnings ?? []) toast("error", w);
      return true;
    } catch (err) {
      toast("error", errorText(err));
      return false;
    }
  }

  async function addRoute(e: SubmitEvent, site: SiteInfo) {
    e.preventDefault();
    const p = port(routeForm.port);
    const path = routeForm.path.trim();
    if (p === null || !path) return;
    const key = (x: string) => x.replace(/\/+$/, "");
    const rest = (site.routes ?? []).filter((r) => key(r.path) !== key(path));
    if (await setRoutes(site, [...rest, { path, port: p }])) {
      Object.assign(routeForm, { path: "", port: "" });
    }
  }

  async function removeRoute(site: SiteInfo, path: string) {
    await setRoutes(site, (site.routes ?? []).filter((r) => r.path !== path));
  }

  async function remove(site: SiteInfo) {
    if (!confirm(`Remove ${site.domain}? Its files stay where they are.`)) return;
    try {
      const d = await daemon();
      const r = await d.call<{ warnings?: string[] }>("sites.remove", { name: site.name });
      await refreshSites();
      toast("ok", `${site.domain} removed`);
      for (const w of r.warnings ?? []) toast("error", w);
    } catch (err) {
      toast("error", errorText(err));
    }
  }
</script>

<div class="page flex flex-col gap-5">
  <header>
    <h1 class="title">Sites</h1>
    <p class="mt-1.5 text-soft">
      Folders and local dev servers at <code>.test</code> names, over HTTP and HTTPS.
    </p>
  </header>

  {#if adding}
    <form class="card grid grid-cols-1 gap-3 p-4 md:grid-cols-2" onsubmit={save} aria-label="Add site">
      <fieldset class="flex gap-4 text-sm md:col-span-2">
        <legend class="label">Serves</legend>
        <label class="flex items-center gap-1.5">
          <input type="radio" name="kind" value="folder" bind:group={form.kind} /> A folder (Nginx or Apache, PHP)
        </label>
        <label class="flex items-center gap-1.5">
          <input type="radio" name="kind" value="app" bind:group={form.kind} /> An app on a local port
        </label>
      </fieldset>
      {#if form.kind === "folder"}
        <div class="md:col-span-2">
          <label class="label" for="root">Folder</label>
          <div class="flex gap-2">
            <input id="root" class="field" bind:value={form.root} placeholder="C:\www\my-project\public" required />
            <button type="button" class="btn shrink-0" onclick={pick}><FolderOpen class="size-4" /> Browse</button>
          </div>
        </div>
      {:else}
        <div class="md:col-span-2">
          <label class="label" for="port">Port</label>
          <input id="port" class="field w-32" bind:value={form.port} inputmode="numeric" placeholder="3000" required />
          <p class="mt-1 text-[13px] text-muted">
            Your dev server on 127.0.0.1 (Vite, Next.js, Go, Django). Needs the front proxy, on by default.
          </p>
        </div>
      {/if}
      <div>
        <label class="label" for="name">Name</label>
        <input id="name" class="field" bind:value={form.name} placeholder="shop" required aria-invalid={!nameOk} />
        <p class="mt-1 text-[13px] {nameOk ? 'text-muted' : 'text-err'}">
          {nameOk ? `Opens at ${form.domain.trim() || `${form.name || "name"}.test`}` : "Lowercase letters, digits and dashes"}
        </p>
      </div>
      <div>
        <label class="label" for="domain">Domain (optional)</label>
        <input id="domain" class="field" bind:value={form.domain} placeholder="{form.name || 'name'}.test" />
      </div>
      {#if form.kind === "folder"}
        <div>
          <label class="label" for="php">PHP</label>
          <select id="php" class="field" bind:value={form.php}>
            <option value="">None (static files)</option>
            {#each phpVersions as v (v)}<option value={v}>PHP {v}</option>{/each}
          </select>
        </div>
        <div>
          <label class="label" for="server">Web server</label>
          <select id="server" class="field" bind:value={form.server}>
            <option value="nginx">Nginx (ports 80/443)</option>
            <option value="apache">Apache</option>
          </select>
        </div>
      {/if}
      {#if formError}
        <p class="selectable text-sm text-err md:col-span-2" role="alert">{formError}</p>
      {/if}
      <div class="flex justify-end gap-2 md:col-span-2">
        <button type="button" class="btn" onclick={close}>Cancel</button>
        <button class="btn btn-primary" disabled={saving || !nameOk || !formReady}>
          {saving ? "Adding…" : "Add site"}
        </button>
      </div>
    </form>
  {/if}

  <ul class="card divide-y divide-line">
    {#each app.sites as site (site.name)}
      <li class="flex flex-wrap items-center gap-4 px-4 py-3">
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2 text-sm">
            <span class="font-semibold">{site.domain}</span>
            {#if site.module}<span class="rounded bg-panel-2 px-1.5 py-0.5 text-xs text-muted">built in</span>{/if}
          </div>
          {#if site.proxy}
            <div class="selectable mt-0.5 text-[13px] text-muted">App on 127.0.0.1:{site.proxy}</div>
          {:else}
            <div class="selectable mt-0.5 truncate text-[13px] text-muted" title={site.root}>{site.root}</div>
          {/if}
          {#each site.routes ?? [] as r (r.path)}
            <div class="selectable mt-0.5 text-[13px] text-muted">{r.path} → 127.0.0.1:{r.port}</div>
          {/each}
          {#each site.warnings ?? [] as w (w)}
            <div class="mt-1 flex items-center gap-1 text-[13px] text-warn"><TriangleAlert class="size-3.5" /> {w}</div>
          {/each}
        </div>
        <span class="hidden text-[13px] text-muted md:inline">
          {#if site.proxy}
            app
          {:else}
            {site.php_version ? `PHP ${site.php_version}` : site.php ? `PHP ${site.php} (not installed)` : "static"}
            · {site.server}
          {/if}
        </span>
        <div class="flex items-center gap-0.5">
          <a href={site.url} target="_blank" rel="noreferrer" class="btn-icon" title={site.url} aria-label="Open {site.url}">
            <ExternalLink class="size-4" />
          </a>
          {#if site.https_url}
            <a href={site.https_url} target="_blank" rel="noreferrer" class="btn-icon" title={site.https_url} aria-label="Open {site.https_url}">
              <Lock class="size-4" />
            </a>
          {/if}
          <button
            class="btn-icon {routesOf === site.name ? 'text-accent' : ''}"
            disabled={!!site.module}
            title={site.module ? "Built-in sites have no path rules" : "Path rules"}
            aria-label="Path rules of {site.domain}"
            aria-expanded={routesOf === site.name}
            onclick={() => (routesOf = routesOf === site.name ? null : site.name)}
          >
            <RouteIcon class="size-4" />
          </button>
          <button
            class="btn-icon hover:text-err"
            disabled={!!site.module}
            title={site.module ? "Comes with its module; turn the module off instead" : "Remove"}
            aria-label="Remove {site.domain}"
            onclick={() => remove(site)}
          >
            <Trash2 class="size-4" />
          </button>
        </div>
        {#if routesOf === site.name}
          <div class="w-full rounded bg-panel-2 p-3 text-[13px]">
            <p class="text-muted">
              Send a path and everything below it to another port on 127.0.0.1, such as <code>/socket</code> to a
              WebSocket server. The path is passed on unchanged.
            </p>
            <ul class="mt-2 flex flex-col gap-1">
              {#each site.routes ?? [] as r (r.path)}
                <li class="flex items-center gap-2">
                  <span class="selectable font-mono">{r.path}</span> → 127.0.0.1:{r.port}
                  <button class="btn-icon hover:text-err" aria-label="Remove rule {r.path}" onclick={() => removeRoute(site, r.path)}>
                    <X class="size-3.5" />
                  </button>
                </li>
              {:else}
                <li class="text-muted">No path rules.</li>
              {/each}
            </ul>
            <form class="mt-2 flex flex-wrap items-center gap-2" onsubmit={(e) => addRoute(e, site)} aria-label="Add path rule">
              <input class="field w-40" bind:value={routeForm.path} placeholder="/socket" aria-label="Path" required />
              <input class="field w-24" bind:value={routeForm.port} inputmode="numeric" placeholder="6001" aria-label="Port" required />
              <button class="btn" disabled={!routeForm.path.trim().startsWith("/") || port(routeForm.port) === null}>
                <Plus class="size-4" /> Add rule
              </button>
            </form>
          </div>
        {/if}
      </li>
    {:else}
      <li class="px-4 py-8 text-center text-sm text-muted">No sites yet. Add a folder to serve it at a .test name.</li>
    {/each}
  </ul>
</div>
