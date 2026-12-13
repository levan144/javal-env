<script lang="ts">
  import { ExternalLink, FolderOpen, Lock, Plus, Trash2, TriangleAlert } from "@lucide/svelte";
  import { daemon } from "../lib/daemon";
  import { app, errorText, refreshSites, toast } from "../lib/state.svelte";
  import type { InstalledVersion, SiteAddParams, SiteInfo } from "../lib/types";

  let adding = $state(false);
  let saving = $state(false);
  let formError = $state<string | null>(null);
  let phpVersions = $state<string[]>([]);
  const form = $state({ name: "", root: "", php: "", server: "nginx", domain: "" });

  /** Site names the daemon accepts: lowercase letters, digits and `-`. */
  const NAME = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
  const nameOk = $derived(form.name === "" || NAME.test(form.name));

  async function openForm() {
    adding = true;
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
    const params: SiteAddParams = { name: form.name, root: form.root, server: form.server };
    if (form.php) params.php = form.php;
    if (form.domain.trim()) params.domain = form.domain.trim();
    try {
      const d = await daemon();
      const site = await d.call<SiteInfo>("sites.add", params);
      await refreshSites();
      toast("ok", `${site.domain} is ready`);
      for (const w of site.warnings ?? []) toast("error", w);
      adding = false;
      Object.assign(form, { name: "", root: "", domain: "" });
    } catch (err) {
      formError = errorText(err);
    } finally {
      saving = false;
    }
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

<div class="flex flex-col gap-4 p-6">
  <header class="flex items-start justify-between gap-4">
    <div>
      <h1 class="text-lg font-semibold">Sites</h1>
      <p class="text-[13px] text-muted">Folders served at <code>.test</code> names, over HTTP and HTTPS.</p>
    </div>
    {#if !adding}
      <button class="btn btn-primary" onclick={openForm}><Plus class="size-4" /> Add site</button>
    {/if}
  </header>

  {#if adding}
    <form class="card grid grid-cols-1 gap-3 p-4 md:grid-cols-2" onsubmit={save} aria-label="Add site">
      <div class="md:col-span-2">
        <label class="label" for="root">Folder</label>
        <div class="flex gap-2">
          <input id="root" class="field" bind:value={form.root} placeholder="C:\www\my-project\public" required />
          <button type="button" class="btn shrink-0" onclick={pick}><FolderOpen class="size-4" /> Browse</button>
        </div>
      </div>
      <div>
        <label class="label" for="name">Name</label>
        <input id="name" class="field" bind:value={form.name} placeholder="shop" required aria-invalid={!nameOk} />
        <p class="mt-1 text-xs {nameOk ? 'text-muted' : 'text-err'}">
          {nameOk ? `Opens at ${form.domain.trim() || `${form.name || "name"}.test`}` : "Lowercase letters, digits and dashes"}
        </p>
      </div>
      <div>
        <label class="label" for="domain">Domain (optional)</label>
        <input id="domain" class="field" bind:value={form.domain} placeholder="{form.name || 'name'}.test" />
      </div>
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
          <option value="apache">Apache (ports 8080/8443)</option>
        </select>
      </div>
      {#if formError}
        <p class="selectable text-[13px] text-err md:col-span-2" role="alert">{formError}</p>
      {/if}
      <div class="flex justify-end gap-2 md:col-span-2">
        <button type="button" class="btn" onclick={() => (adding = false)}>Cancel</button>
        <button class="btn btn-primary" disabled={saving || !nameOk || !form.name || !form.root}>
          {saving ? "Adding…" : "Add site"}
        </button>
      </div>
    </form>
  {/if}

  <ul class="card divide-y divide-line">
    {#each app.sites as site (site.name)}
      <li class="flex items-center gap-4 px-4 py-3">
        <div class="min-w-0 flex-1">
          <div class="flex items-center gap-2 text-[13px]">
            <span class="font-semibold">{site.domain}</span>
            {#if site.module}<span class="rounded bg-panel-2 px-1.5 py-0.5 text-[11px] text-muted">built in</span>{/if}
          </div>
          <div class="selectable mt-0.5 truncate text-xs text-muted" title={site.root}>{site.root}</div>
          {#each site.warnings ?? [] as w (w)}
            <div class="mt-1 flex items-center gap-1 text-xs text-warn"><TriangleAlert class="size-3.5" /> {w}</div>
          {/each}
        </div>
        <span class="hidden text-xs text-muted md:inline">
          {site.php_version ? `PHP ${site.php_version}` : site.php ? `PHP ${site.php} (not installed)` : "static"}
          · {site.server}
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
            class="btn-icon hover:text-err"
            disabled={!!site.module}
            title={site.module ? "Comes with its module; turn the module off instead" : "Remove"}
            aria-label="Remove {site.domain}"
            onclick={() => remove(site)}
          >
            <Trash2 class="size-4" />
          </button>
        </div>
      </li>
    {:else}
      <li class="px-4 py-8 text-center text-[13px] text-muted">No sites yet. Add a folder to serve it at a .test name.</li>
    {/each}
  </ul>
</div>
