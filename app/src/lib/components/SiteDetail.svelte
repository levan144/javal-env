<script lang="ts">
  import { CodeXml, Copy, ExternalLink, FolderOpen, Play, Plus, SquareTerminal, TriangleAlert, X } from "@lucide/svelte";
  import type { Snippet } from "svelte";
  import { daemon } from "../daemon";
  import { serviceLabel } from "../format";
  import { href } from "../route";
  import { isLive, siteState } from "../services";
  import { parsePort, withRoute } from "../sites";
  import { app, errorText, refreshServices, refreshSites, serviceAction, toast } from "../state.svelte";
  import type { DesktopTool, PathRoute, SiteDetected, SiteInfo, SiteUpdateParams } from "../types";
  import Segmented from "./Segmented.svelte";
  import SiteRules from "./SiteRules.svelte";
  import StateDot from "./StateDot.svelte";

  /** One site: what it is, and every setting changed in place. */
  let { site, php, tools }: { site: SiteInfo; php: string[]; tools: DesktopTool[] } = $props();

  let tab = $state<"general" | "config">("general");
  let busy = $state(false);
  let editing = $state<"domain" | "port" | "route" | "remove" | null>(null);
  let text = $state("");
  let routePort = $state("");

  const status = $derived(siteState(app, site));
  const server = $derived(app.services.find((s) => s.name === site.server && s.module_enabled));
  const startable = $derived(!!server?.version && !isLive(server) && server.status !== "sleeping" && server.status !== "stopping");
  const phpKnown = $derived(!site.php || php.includes(site.php));

  async function run(work: () => Promise<string>, warnings: () => string[] = () => []) {
    if (busy) return;
    busy = true;
    try {
      const done = await work();
      editing = null;
      toast("ok", done);
      for (const w of warnings()) toast("error", w);
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      // Also after a failure: show what is really saved. PHP pools come and
      // go with the sites that need them.
      await Promise.all([refreshSites(), refreshServices()]).catch(() => {});
      busy = false;
    }
  }

  async function call<T extends { warnings?: string[] }>(method: string, params: unknown, done: (r: T) => string) {
    let warnings: string[] = [];
    await run(
      async () => {
        const r = await (await daemon()).call<T>(method, params);
        warnings = r.warnings ?? [];
        return done(r);
      },
      () => warnings,
    );
  }

  const update = (change: Omit<SiteUpdateParams, "name">, done: (s: SiteInfo) => string) =>
    call<SiteInfo>("sites.update", { name: site.name, ...change }, done);

  async function changeFolder() {
    // `site` is whichever site is open by the time the picker closes.
    const { name, root } = site;
    let dir: string | null = null;
    try {
      dir = await (await daemon()).pickFolder();
    } catch (e) {
      toast("error", errorText(e));
    }
    if (!dir) return;
    // For a project, serve its public folder and never the files around it.
    const found = await (await daemon()).call<SiteDetected>("sites.detect", { folder: dir }).catch(() => null);
    const next = found?.root ?? dir;
    if (next === root) {
      toast("ok", dir === root ? "The site already serves this folder" : `The site already serves the public part of this project: ${root}`);
    } else {
      await call<SiteInfo>("sites.update", { name, root: next }, (s) => `${s.domain} serves the new folder`);
    }
  }

  const setRoutes = (routes: PathRoute[], done: string) => call<SiteInfo>("sites.set_routes", { name: site.name, routes }, () => done);

  function edit(what: typeof editing, value = "") {
    editing = what;
    text = value;
    routePort = "";
  }

  async function openIn(tool: DesktopTool) {
    try {
      await (await daemon()).openSite(site.name, tool.id);
    } catch (e) {
      toast("error", errorText(e));
    }
  }

  async function copy(value: string) {
    try {
      await navigator.clipboard.writeText(value);
      toast("ok", "Address copied");
    } catch {
      toast("error", "Could not copy the address");
    }
  }

  function remove() {
    // Another site may be open when the answer comes.
    const { name, domain } = site;
    void call<{ warnings?: string[] }>("sites.remove", { name }, () => {
      if (location.hash === href("sites", name)) location.hash = href("sites");
      return `${domain} removed`;
    });
  }
</script>

{#snippet row(label: string, body: Snippet)}
  <div class="grid items-center gap-x-4 gap-y-1.5 border-t border-line px-5 py-2.5 first:border-t-0 @lg:min-h-14 @lg:grid-cols-[130px_minmax(0,1fr)]">
    <div class="text-sm text-muted">{label}</div>
    <div class="flex min-w-0 flex-wrap items-center gap-2.5">{@render body()}</div>
  </div>
{/snippet}

<div class="@container flex min-w-0 flex-col gap-4">
  <header class="flex flex-wrap items-start gap-x-4 gap-y-3">
    <div class="min-w-0 flex-1">
      <h1 class="title truncate">{site.domain}</h1>
      <p class="mt-1 flex items-center gap-2.5 text-soft"><StateDot tone={status.tone} />{site.project && !site.module ? `${site.project}, ` : ""}{status.text}</p>
    </div>
    {#if startable}
      <button class="btn" disabled={busy} onclick={() => run(async () => (await serviceAction("start", site.server), `Asked ${serviceLabel(site.server)} to start`))}>
        <Play class="size-4" /> Start {serviceLabel(site.server)}
      </button>
    {/if}
    <a class="btn btn-primary" href={site.url} target="_blank" rel="noreferrer"><ExternalLink class="size-4" /> Open site</a>
  </header>

  {#if site.folder && !site.module && tools.length > 0}
    <div class="flex flex-wrap gap-2" role="group" aria-label="Open the project folder in">
      {#each tools as t (t.id)}
        {@const Icon = t.id === "folder" ? FolderOpen : t.id === "terminal" ? SquareTerminal : CodeXml}
        <button class="btn" title={site.folder} onclick={() => openIn(t)}><Icon class="size-4" /> {t.label}</button>
      {/each}
    </div>
  {/if}

  {#if site.warnings?.length}
    <section class="rounded-[14px] border border-(--alert-line) bg-(--alert) px-5 py-4" aria-label="Problems">
      {#each site.warnings as w (w)}
        <p class="flex gap-2.5 text-sm text-(--alert-text)"><TriangleAlert class="mt-0.5 size-4 shrink-0 text-(--alert-title)" /><span class="selectable">{w}</span></p>
      {/each}
      <a class="btn mt-3 h-8 border-(--alert-line) bg-transparent text-(--alert-title) hover:bg-(--alert-line)" href={href("modules")}>Open Modules</a>
    </section>
  {/if}

  {#if !site.proxy && !site.module}
    <div class="flex gap-1 border-b border-line" role="tablist">
      {#each [["general", "General"], ["config", `${serviceLabel(site.server)} config`]] as const as [id, label] (id)}
        <button
          role="tab"
          aria-selected={tab === id}
          class="-mb-px border-b-2 px-4 py-2 text-sm font-medium {tab === id ? 'border-accent text-fg' : 'border-transparent text-muted hover:text-fg'}"
          onclick={() => (tab = id)}>{label}</button
        >
      {/each}
    </div>
  {/if}

  {#if tab === "config" && !site.proxy && !site.module}
    {#key site.server}<SiteRules {site} />{/key}
  {:else}
    <section class="card" aria-label="Settings of {site.domain}">
      {#snippet folder()}
        <span class="selectable min-w-0 flex-1 font-mono text-[13px] break-all">{site.root}</span>
        {#if !site.module}<button class="btn h-8" disabled={busy} onclick={changeFolder}>Change</button>{/if}
      {/snippet}
      {#snippet servers()}
        {#if site.module}
          {serviceLabel(site.server)}
        {:else}
          <Segmented
            label="Web server"
            options={[
              { id: "nginx", label: "Nginx" },
              { id: "apache", label: "Apache" },
            ]}
            value={site.server}
            disabled={busy}
            onchange={(id) => id !== site.server && void update({ server: id }, (s) => `${s.domain} now runs on ${serviceLabel(id)}`)}
          />
        {/if}
      {/snippet}
      {#snippet versions()}
        {#if site.module}
          {site.php_version ?? site.php ?? "Off"}
        {:else}
          <select
            class="field w-52"
            aria-label="PHP version"
            disabled={busy}
            value={site.php ?? ""}
            onchange={(e) => {
              const v = e.currentTarget.value;
              // Show the saved version until the daemon has answered.
              e.currentTarget.value = site.php ?? "";
              void update({ php: v }, (s) => (v ? `${s.domain} now uses PHP ${v}` : `PHP is off for ${s.domain}`));
            }}
          >
            {#each php as v (v)}<option value={v}>PHP {v}</option>{/each}
            {#if !phpKnown}
              <option value={site.php}>PHP {site.php}{site.php_version ? ` (${site.php_version})` : ", not installed"}</option>
            {/if}
            <option value="">Off, static files</option>
          </select>
          <a class="quiet-link" href={href("modules")}>Other versions</a>
        {/if}
      {/snippet}
      {#snippet appPort()}
        {#if editing === "port"}
          {@const port = parsePort(text)}
          <form
            class="flex gap-2"
            onsubmit={(e) => {
              e.preventDefault();
              if (port !== null) void update({ proxy: port }, (s) => `${s.domain} goes to port ${port}`);
            }}
          >
            <!-- svelte-ignore a11y_autofocus -->
            <input class="field w-28" bind:value={text} inputmode="numeric" aria-label="Port" autofocus />
            <button class="btn btn-primary" disabled={busy || port === null}>Save</button>
            <button type="button" class="btn" onclick={() => edit(null)}>Cancel</button>
          </form>
        {:else}
          <span>Port <span class="selectable font-mono text-sm">{site.proxy}</span> on this computer</span>
          <button class="btn h-8" disabled={busy} onclick={() => edit("port", `${site.proxy}`)}>Change</button>
        {/if}
      {/snippet}
      {#snippet domain()}
        {#if editing === "domain"}
          <form
            class="flex flex-1 flex-wrap gap-2"
            onsubmit={(e) => {
              e.preventDefault();
              void update({ domain: text.trim() }, (s) => `The site now opens at ${s.domain}`);
            }}
          >
            <!-- svelte-ignore a11y_autofocus -->
            <input class="field w-56" bind:value={text} placeholder="{site.name}.test" aria-label="Domain" spellcheck="false" autofocus />
            <button class="btn btn-primary" disabled={busy}>Save</button>
            <button type="button" class="btn" onclick={() => edit(null)}>Cancel</button>
            <p class="w-full text-[13px] text-muted">Ends in .test or .localhost. Leave empty for {site.name}.test.</p>
          </form>
        {:else}
          <span class="selectable font-mono text-sm break-all">{site.url}</span>
          <button class="btn-icon" onclick={() => copy(site.url)} aria-label="Copy the address" title="Copy"><Copy class="size-4" /></button>
          {#if !site.module}<button class="btn ml-auto h-8" disabled={busy} onclick={() => edit("domain", site.domain)}>Change</button>{/if}
        {/if}
      {/snippet}
      {#snippet rules()}
        <div class="flex w-full flex-col gap-2">
          {#each site.routes ?? [] as r (r.path)}
            <div class="flex items-center gap-2 text-sm">
              <span class="selectable font-mono">{r.path}</span> goes to port <span class="selectable font-mono">{r.port}</span>
              <button
                class="btn-icon size-7 hover:text-err"
                disabled={busy}
                aria-label="Remove rule {r.path}"
                title="Remove"
                onclick={() => setRoutes((site.routes ?? []).filter((x) => x.path !== r.path), `${r.path} removed`)}
              >
                <X class="size-3.5" />
              </button>
            </div>
          {/each}
          {#if editing === "route"}
            {@const port = parsePort(routePort)}
            <form
              class="flex flex-wrap items-center gap-2"
              onsubmit={(e) => {
                e.preventDefault();
                const path = text.trim();
                if (port !== null) void setRoutes(withRoute(site.routes ?? [], path, port), `${path} goes to port ${port}`);
              }}
            >
              <!-- svelte-ignore a11y_autofocus -->
              <input class="field w-36" bind:value={text} placeholder="/socket" aria-label="Path" spellcheck="false" autofocus />
              <input class="field w-24" bind:value={routePort} inputmode="numeric" placeholder="6001" aria-label="Port" />
              <button class="btn btn-primary" disabled={busy || port === null || !text.trim().startsWith("/")}>Save</button>
              <button type="button" class="btn" onclick={() => edit(null)}>Cancel</button>
            </form>
          {:else}
            <div>
              <button class="btn h-8" disabled={busy} onclick={() => edit("route")}><Plus class="size-4" /> Send a path to an app</button>
            </div>
          {/if}
        </div>
      {/snippet}
      {#snippet log()}
        <a class="link text-sm" href={href("services", site.server)}>{serviceLabel(site.server)} log</a>
      {/snippet}

      {#if site.proxy}
        {@render row("Your app", appPort)}
      {:else}
        {@render row("Folder", folder)}
        {@render row("Web server", servers)}
        {@render row("PHP", versions)}
      {/if}
      {@render row("Address", domain)}
      {#if !site.module}{@render row("Path rules", rules)}{/if}
      {#if !site.proxy}{@render row("Log", log)}{/if}
    </section>

    {#if site.module}
      <p class="text-sm text-muted">This site comes with its module. Turn it off in <a class="link" href={href("modules")}>Modules</a>.</p>
    {:else if editing === "remove"}
      <div class="flex flex-wrap items-center gap-2" role="alertdialog" aria-label="Remove {site.domain}">
        <span class="mr-2 text-sm">Remove {site.domain}? Your files stay where they are.</span>
        <button class="btn text-err" disabled={busy} onclick={remove}>Remove site</button>
        <button class="btn" onclick={() => edit(null)}>Keep it</button>
      </div>
    {:else}
      <div><button class="btn text-err" disabled={busy} onclick={() => edit("remove")}>Remove this site</button></div>
    {/if}
  {/if}
</div>
