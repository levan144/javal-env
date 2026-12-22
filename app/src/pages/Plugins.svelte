<script lang="ts">
  import {
    BadgeCheck,
    Download,
    ExternalLink,
    FolderOpen,
    LoaderCircle,
    Plus,
    RefreshCw,
    Search,
    Play,
    Settings2,
    ShieldAlert,
    Trash2,
    TriangleAlert,
  } from "@lucide/svelte";
  import ModuleActions from "../lib/components/ModuleActions.svelte";
  import PluginSettings from "../lib/components/PluginSettings.svelte";
  import { confirmed, daemon } from "../lib/daemon";
  import { PLUGIN_CATEGORIES, filterAvailable, permissionLines, sourceLabel } from "../lib/plugins";
  import { errorText, refreshServices, toast } from "../lib/state.svelte";
  import type {
    AvailablePlugin,
    PluginInfo,
    PluginPermissions,
    PluginSourceInfo,
    PluginsAvailableResult,
  } from "../lib/types";

  type Tab = "browse" | "installed" | "sources";
  let tab = $state<Tab>("browse");

  let installed = $state<PluginInfo[] | null>(null);
  let available = $state<AvailablePlugin[] | null>(null);
  let problems = $state<string[]>([]);
  let sources = $state<PluginSourceInfo[]>([]);
  let loadError = $state<string | null>(null);

  let query = $state("");
  let category = $state("");
  /** The plugin whose permissions are shown for review, by `source|id`. */
  let review = $state<string | null>(null);
  /** A local folder checked and waiting for confirmation. */
  let local = $state<{ path: string; info: PluginInfo } | null>(null);
  /** Plugin whose settings are open. */
  let settingsOf = $state<string | null>(null);
  /** The plugin whose actions are shown. */
  let actionsOf = $state<string | null>(null);
  /** Plugin whose remove choices are shown. */
  let removing = $state<string | null>(null);
  /** Work in progress per plugin id (or "source"). */
  let busy = $state<Record<string, string>>({});

  let newSource = $state({ url: "", key: "", name: "" });

  const shown = $derived(filterAvailable(available ?? [], query, category));
  const updates = $derived((available ?? []).filter((p) => p.update));

  async function loadInstalled() {
    const d = await daemon();
    installed = (await d.call<{ plugins: PluginInfo[] }>("plugins.list")).plugins;
  }

  async function loadAvailable() {
    const d = await daemon();
    const r = await d.call<PluginsAvailableResult>("plugins.available");
    available = r.plugins;
    problems = r.problems ?? [];
  }

  async function loadSources() {
    const d = await daemon();
    sources = (await d.call<{ sources: PluginSourceInfo[] }>("plugins.sources.list")).sources;
  }

  async function loadAll() {
    try {
      await Promise.all([loadInstalled(), loadSources()]);
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
    // The registries can be slow or offline; the rest of the page works without them.
    try {
      await loadAvailable();
    } catch (e) {
      available = [];
      problems = [errorText(e)];
    }
  }

  $effect(() => {
    void loadAll();
  });

  async function run(id: string, what: string, job: () => Promise<string>) {
    busy[id] = what;
    try {
      toast("ok", await job());
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      await Promise.all([
        loadInstalled().catch(() => {}),
        loadAvailable().catch(() => {}),
        refreshServices().catch(() => {}),
      ]);
      delete busy[id];
    }
  }

  function done(p: PluginInfo, verb: string): string {
    for (const w of p.warnings ?? []) toast("error", w);
    return `${p.name} ${p.version ?? ""} ${verb}`;
  }

  /**
   * Install or update to exactly the version shown (and reviewed), from the
   * source shown; the daemon refuses a package that differs from its entry.
   */
  function install(p: AvailablePlugin, verb: "Installing" | "Updating") {
    review = null;
    void run(p.id, verb, async () => {
      const d = await daemon();
      const r = await d.call<PluginInfo>("plugins.install", {
        id: p.id,
        version: p.version,
        source: p.source_url,
      });
      return done(r, verb === "Installing" ? "installed" : "updated");
    });
  }

  /** Updates are reviewed like installs: show the new version's permissions. */
  function reviewUpdate(offer: AvailablePlugin) {
    tab = "browse";
    query = offer.id;
    category = "";
    review = `${offer.source_url}|${offer.id}`;
  }

  function remove(p: PluginInfo, purge: boolean) {
    removing = null;
    void run(p.id, "Removing", async () => {
      const d = await daemon();
      await d.call("plugins.remove", { id: p.id, purge });
      return purge ? `${p.name} and its data removed` : `${p.name} removed; its data was kept`;
    });
  }

  async function pickLocal() {
    const d = await daemon();
    const path = await d.pickFolder();
    if (!path) return;
    try {
      local = { path, info: await d.call<PluginInfo>("plugins.inspect_local", { path }) };
    } catch (e) {
      toast("error", errorText(e));
    }
  }

  function installLocal() {
    const l = local;
    if (!l) return;
    local = null;
    void run(l.info.id, "Installing", async () => {
      const d = await daemon();
      const r = await d.call<PluginInfo>("plugins.install_local", {
        path: l.path,
        // Refused if the folder changed after this review.
        expected: { id: l.info.id, version: l.info.version, permissions: l.info.permissions },
      });
      return done(r, "installed from the folder");
    });
  }

  async function addSource(e: SubmitEvent) {
    e.preventDefault();
    busy.source = "Adding";
    try {
      const d = await daemon();
      const r = await d.call<{ sources: PluginSourceInfo[] }>("plugins.sources.add", {
        url: newSource.url.trim(),
        key: newSource.key.trim(),
        name: newSource.name.trim() || null,
      });
      sources = r.sources;
      newSource = { url: "", key: "", name: "" };
      toast("ok", "Source added");
      await loadAvailable().catch(() => {});
    } catch (err) {
      toast("error", errorText(err));
    } finally {
      delete busy.source;
    }
  }

  async function removeSource(s: PluginSourceInfo) {
    if (!(await confirmed(`Remove the source ${s.name}? Plugins installed from it stay, but get no updates.`))) return;
    try {
      const d = await daemon();
      sources = (await d.call<{ sources: PluginSourceInfo[] }>("plugins.sources.remove", { source: s.url })).sources;
      toast("ok", `${s.name} removed`);
      await loadAvailable().catch(() => {});
    } catch (err) {
      toast("error", errorText(err));
    }
  }

  const tabs: [Tab, string][] = [
    ["browse", "Browse"],
    ["installed", "Installed"],
    ["sources", "Sources"],
  ];
</script>

{#snippet permissions(p: PluginPermissions)}
  <ul class="flex flex-col gap-1 text-[13px]">
    {#each permissionLines(p) as line (line)}
      <li class="flex items-start gap-1.5"><span class="mt-1.5 size-1 shrink-0 rounded-full bg-muted"></span>{line}</li>
    {/each}
  </ul>
{/snippet}

<div class="page flex flex-col gap-5">
  <header class="flex flex-wrap items-start gap-3">
    <div class="min-w-0 flex-1">
      <h1 class="title">Plugins</h1>
      <p class="mt-1.5 text-soft">
        Add services that do not ship with Javal Env. Plugins only run programs on 127.0.0.1 and are checked
        against their signed listing before they install.
      </p>
    </div>
    <button class="btn" onclick={pickLocal} title="For plugin authors: install an unsigned plugin folder">
      <FolderOpen class="size-4" /> Install from folder
    </button>
  </header>

  {#if loadError}
    <p class="selectable text-sm text-err" role="alert">{loadError}</p>
  {/if}

  {#if local}
    <section class="card flex flex-col gap-3 border-warn px-4 py-3" aria-label="Review local plugin">
      <div class="flex items-center gap-2 text-sm">
        <ShieldAlert class="size-4 text-warn" />
        <span class="font-semibold">{local.info.name} {local.info.version ?? ""}</span>
        <span class="text-[13px] text-muted">unsigned, from {local.path}</span>
      </div>
      <p class="text-[13px] text-muted">{local.info.description}</p>
      {@render permissions(local.info.permissions)}
      <div class="flex justify-end gap-2">
        <button class="btn" onclick={() => (local = null)}>Cancel</button>
        <button class="btn btn-primary" onclick={installLocal}>Install</button>
      </div>
    </section>
  {/if}

  <div class="flex gap-1 border-b border-line" role="tablist">
    {#each tabs as [id, label] (id)}
      <button
        role="tab"
        aria-selected={tab === id}
        class="-mb-px border-b-2 px-3 py-1.5 text-sm {tab === id
          ? 'border-accent font-medium text-accent'
          : 'border-transparent text-muted hover:text-fg'}"
        onclick={() => (tab = id)}
      >
        {label}
        {#if id === "installed" && updates.length > 0}
          <span class="ml-1 rounded-full bg-accent px-1.5 text-xs text-on-accent">{updates.length}</span>
        {/if}
      </button>
    {/each}
  </div>

  {#if problems.length > 0 && tab !== "installed"}
    <div class="flex items-start gap-2 rounded-lg border border-line bg-panel px-3 py-2 text-sm text-warn">
      <TriangleAlert class="mt-0.5 size-4 shrink-0" />
      <ul class="selectable flex flex-col gap-0.5">
        {#each problems as p, i (i)}<li>{p}</li>{/each}
      </ul>
    </div>
  {/if}

  {#if tab === "browse"}
    <div class="flex flex-wrap items-center gap-2">
      <div class="relative min-w-48 flex-1">
        <Search class="pointer-events-none absolute top-2 left-2.5 size-4 text-muted" />
        <input class="field pl-8" placeholder="Search plugins" bind:value={query} aria-label="Search plugins" />
      </div>
      <select class="field w-40" bind:value={category} aria-label="Category">
        {#each PLUGIN_CATEGORIES as [id, label] (id)}<option value={id}>{label}</option>{/each}
      </select>
    </div>

    {#if available === null}
      <p class="text-sm text-muted">Loading plugins…</p>
    {:else if shown.length === 0}
      <p class="text-sm text-muted">
        {available.length === 0 ? "No plugin source offers anything yet." : "No plugins match."}
      </p>
    {:else}
      <ul class="card divide-y divide-line">
        {#each shown as p, i (`${i}|${p.source_url}|${p.id}`)}
          {@const key = `${p.source_url}|${p.id}`}
          <li class="flex flex-col gap-3 px-4 py-3">
            <div class="flex flex-col gap-3 md:flex-row md:items-center">
              <div class="min-w-0 flex-1">
                <div class="flex flex-wrap items-center gap-2 text-sm">
                  <span class="font-semibold">{p.name}</span>
                  <span class="text-[13px] text-muted">{p.version}</span>
                  {#if p.official}
                    <span class="flex items-center gap-1 text-[13px] text-accent"><BadgeCheck class="size-3.5" /> Official</span>
                  {:else}
                    <span class="text-[13px] text-muted">from {p.source}</span>
                  {/if}
                  {#if busy[p.id]}
                    <span class="flex items-center gap-1 text-[13px] text-muted">
                      <LoaderCircle class="size-3.5 animate-spin" /> {busy[p.id]}…
                    </span>
                  {/if}
                </div>
                <p class="mt-0.5 text-[13px] text-muted">{p.description}</p>
                <p class="mt-0.5 text-xs text-muted">
                  {p.id}{p.author ? ` · ${p.author}` : ""}{p.license ? ` · ${p.license}` : ""}
                  {#if p.homepage}
                    · <a href={p.homepage} target="_blank" rel="noreferrer" class="inline-flex items-center gap-0.5 hover:text-fg">
                      Website <ExternalLink class="size-3" />
                    </a>
                  {/if}
                </p>
              </div>
              <div class="flex shrink-0 items-center gap-2">
                {#if p.installed_version && p.update}
                  <button
                    class="btn btn-primary"
                    disabled={!!busy[p.id]}
                    aria-expanded={review === key}
                    onclick={() => (review = review === key ? null : key)}
                  >
                    <RefreshCw class="size-4" /> Update to {p.version}
                  </button>
                {:else if p.installed_version}
                  <span class="text-[13px] text-muted">Installed {p.installed_version}</span>
                {:else}
                  <button
                    class="btn"
                    disabled={!!busy[p.id]}
                    aria-expanded={review === key}
                    onclick={() => (review = review === key ? null : key)}
                  >
                    <Download class="size-4" /> Install
                  </button>
                {/if}
              </div>
            </div>
            {#if review === key}
              <div class="flex flex-col gap-2 rounded-lg bg-panel-2 px-3 py-2">
                <p class="text-[13px] font-medium">{p.name} will:</p>
                {@render permissions(p.permissions)}
                <div class="flex justify-end gap-2">
                  <button class="btn" onclick={() => (review = null)}>Cancel</button>
                  <button class="btn btn-primary" onclick={() => install(p, p.installed_version ? "Updating" : "Installing")}>
                    {p.installed_version ? "Update to" : "Install"} {p.version}
                  </button>
                </div>
              </div>
            {/if}
          </li>
        {/each}
      </ul>
    {/if}
  {:else if tab === "installed"}
    {#if installed === null}
      <p class="text-sm text-muted">Loading…</p>
    {:else if installed.length === 0}
      <p class="text-sm text-muted">No plugins installed. Browse to add one.</p>
    {:else}
      <ul class="card divide-y divide-line">
        {#each installed as p (p.id)}
          {@const offer = updates.find((u) => u.id === p.id)}
          <li class="flex flex-col gap-3 px-4 py-3">
            <div class="flex flex-col gap-3 md:flex-row md:items-center">
              <div class="min-w-0 flex-1">
                <div class="flex flex-wrap items-center gap-2 text-sm">
                  <span class="font-semibold">{p.name}</span>
                  <span class="text-[13px] text-muted">{p.version ?? ""}</span>
                  <span class="text-[13px] text-muted">{sourceLabel(p.source)}</span>
                  {#if !p.error}
                    <span class="text-[13px] {p.enabled ? 'text-ok' : 'text-muted'}">{p.enabled ? "On" : "Off"}</span>
                  {/if}
                  {#if busy[p.id]}
                    <span class="flex items-center gap-1 text-[13px] text-muted">
                      <LoaderCircle class="size-3.5 animate-spin" /> {busy[p.id]}…
                    </span>
                  {/if}
                </div>
                {#if p.error}
                  <p class="selectable mt-0.5 text-[13px] text-err">Does not load: {p.error}</p>
                {:else}
                  <p class="mt-0.5 text-[13px] text-muted">{p.description}</p>
                {/if}
              </div>
              <div class="flex shrink-0 items-center gap-2">
                {#if offer}
                  <button class="btn btn-primary" disabled={!!busy[p.id]} onclick={() => reviewUpdate(offer)}
                    title="Review what the new version does first">
                    <RefreshCw class="size-4" /> Update to {offer.version}
                  </button>
                {/if}
                {#if !p.error}
                  <button
                    class="btn"
                    aria-expanded={settingsOf === p.id}
                    onclick={() => (settingsOf = settingsOf === p.id ? null : p.id)}
                  >
                    <Settings2 class="size-4" /> Settings
                  </button>
                  {#if (p.permissions.actions ?? []).length > 0}
                    <button
                      class="btn"
                      aria-expanded={actionsOf === p.id}
                      onclick={() => (actionsOf = actionsOf === p.id ? null : p.id)}
                    >
                      <Play class="size-4" /> Actions
                    </button>
                  {/if}
                {/if}
                <button
                  class="btn-icon"
                  disabled={!!busy[p.id]}
                  title="Remove"
                  aria-label="Remove {p.name}"
                  aria-expanded={removing === p.id}
                  onclick={() => (removing = removing === p.id ? null : p.id)}
                >
                  <Trash2 class="size-4" />
                </button>
              </div>
            </div>
            {#if removing === p.id}
              <div class="flex flex-wrap items-center justify-end gap-2 rounded-lg bg-panel-2 px-3 py-2">
                <span class="mr-auto text-[13px]">Remove {p.name}? Its services stop.</span>
                <button class="btn" onclick={() => (removing = null)}>Cancel</button>
                <button class="btn btn-primary" onclick={() => remove(p, false)}>Remove, keep data</button>
                <button class="btn text-err" onclick={() => remove(p, true)}>Remove and delete data</button>
              </div>
            {/if}
            {#if settingsOf === p.id}
              <div class="rounded-lg bg-panel-2 px-3 py-3">
                <PluginSettings module={p.id} name={p.name} />
              </div>
            {/if}
            {#if actionsOf === p.id}
              <div class="rounded-lg bg-panel-2 px-3 py-3">
                <ModuleActions module={p.id} name={p.name} />
              </div>
            {/if}
          </li>
        {/each}
      </ul>
      <p class="text-[13px] text-muted">Turn plugins on or off and install their program versions on the Modules page.</p>
    {/if}
  {:else}
    <ul class="card divide-y divide-line">
      {#each sources as s, i (i)}
        <li class="flex items-center gap-3 px-4 py-3">
          <div class="min-w-0 flex-1">
            <div class="flex items-center gap-2 text-sm">
              <span class="font-semibold">{s.official ? "Official registry" : s.name}</span>
              {#if s.official}<BadgeCheck class="size-3.5 text-accent" />{/if}
            </div>
            <p class="selectable truncate text-[13px] text-muted">{s.url}</p>
            {#if !s.official}
              <p class="selectable truncate font-mono text-xs text-muted" title={s.key}>key {s.key}</p>
            {/if}
          </div>
          {#if !s.official}
            <button class="btn-icon" title="Remove source" aria-label="Remove source {s.name}" onclick={() => removeSource(s)}>
              <Trash2 class="size-4" />
            </button>
          {/if}
        </li>
      {/each}
    </ul>

    <form class="card grid grid-cols-1 gap-3 px-4 py-3 md:grid-cols-2" onsubmit={addSource}>
      <div class="flex items-start gap-2 text-[13px] text-warn md:col-span-2">
        <ShieldAlert class="mt-0.5 size-4 shrink-0" />
        <span>
          Plugins from a source run programs with your rights. Add only sources you trust; each one is checked
          against the key you enter here and cannot offer official plugins.
        </span>
      </div>
      <div class="flex flex-col gap-1">
        <label class="label" for="src-url">URL</label>
        <input id="src-url" class="field" placeholder="https://plugins.example.com/" bind:value={newSource.url} required />
      </div>
      <div class="flex flex-col gap-1">
        <label class="label" for="src-name">Name (optional)</label>
        <input id="src-name" class="field" placeholder="example" bind:value={newSource.name} />
      </div>
      <div class="flex flex-col gap-1 md:col-span-2">
        <label class="label" for="src-key">Public key</label>
        <input
          id="src-key"
          class="field font-mono"
          placeholder="64 hex characters from the source's website"
          bind:value={newSource.key}
          required
          aria-invalid={newSource.key.trim() !== "" && !/^[0-9a-fA-F]{64}$/.test(newSource.key.trim())}
        />
      </div>
      <div class="flex justify-end md:col-span-2">
        <button
          class="btn btn-primary"
          disabled={!!busy.source || !newSource.url.trim().startsWith("https://") || !/^[0-9a-fA-F]{64}$/.test(newSource.key.trim())}
        >
          <Plus class="size-4" /> Add source
        </button>
      </div>
    </form>
  {/if}
</div>
