<script lang="ts">
  import { FolderOpen } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { inFolder, isSiteName, parsePort } from "../sites";
  import { app, errorText, refreshServices, refreshSites, toast } from "../state.svelte";
  import type { SiteAddParams, SiteCreateParams, SiteDetected, SiteInfo, SiteTemplates } from "../types";
  import Segmented from "./Segmented.svelte";

  /** Dialog that adds a site. `onclose` gets the new site's name, or null. */
  let { php, onclose }: { php: string[]; onclose: (added: string | null) => void } = $props();

  /** Where the last new project went. */
  const PARENT = "new-project-folder";

  const form = $state({
    kind: "folder" as "folder" | "new" | "app",
    name: "",
    root: "",
    php: "",
    server: "nginx",
    port: "",
    template: "",
    parent: localStorage.getItem(PARENT) ?? "",
  });
  let templates = $state<SiteTemplates["templates"]>([]);
  let box: HTMLDialogElement | undefined = $state();
  let saving = $state(false);
  let error = $state<string | null>(null);
  let added: string | null = null;
  /** What the chosen folder holds. */
  let found = $state<SiteDetected | null>(null);
  /** Counts looks, so a slow answer about an older folder is dropped. */
  let look = 0;
  let looking: Promise<void> = Promise.resolve();
  /** The name we suggested; replaced with the folder unless the user edits it. */
  let suggested = "";
  /** The project folder we replaced with its public part; typed again, it stays. */
  let replaced = "";
  /**
   * The newest PHP until the user picks. Also for plain HTML: with PHP off, a
   * PHP file somewhere below would be sent to the browser as text.
   */
  let phpPicked = $state(false);
  const phpChoice = $derived(phpPicked ? form.php : (php[0] ?? ""));

  const nameOk = $derived(form.name === "" || isSiteName(form.name));
  // Adding a name again would replace that site without a word.
  const taken = $derived(app.sites.some((s) => s.name === form.name && !s.module));
  const template = $derived(templates.find((t) => t.id === form.template));
  const filled = $derived(
    form.kind === "folder"
      ? !!form.root.trim()
      : form.kind === "app"
        ? parsePort(form.port) !== null
        : !!template && !template.missing?.length && !!form.parent.trim() && !!phpChoice,
  );
  const ready = $derived(isSiteName(form.name) && !taken && filled);

  $effect(() => {
    box?.showModal();
  });

  async function choose(kind: typeof form.kind) {
    form.kind = kind;
    if (kind !== "new") return;
    try {
      const r = await (await daemon()).call<SiteTemplates>("sites.templates");
      templates = r.templates;
      form.parent ||= r.folder;
      form.template ||= (r.templates.find((t) => !t.missing?.length) ?? r.templates[0])?.id ?? "";
    } catch (e) {
      error = errorText(e);
    }
  }

  async function pick() {
    try {
      const dir = await (await daemon()).pickFolder();
      if (!dir) return;
      if (form.kind === "new") {
        form.parent = dir;
        return;
      }
      form.root = dir;
      await (looking = detect());
    } catch (e) {
      error = errorText(e);
    }
  }

  async function detect() {
    const folder = form.root.trim();
    const mine = ++look;
    found = null;
    if (!folder) return;
    try {
      const d = await (await daemon()).call<SiteDetected>("sites.detect", { folder });
      if (mine !== look) return;
      found = d;
      if (d.root !== folder && replaced !== folder) {
        form.root = d.root;
        replaced = folder;
      }
      if (d.name && (!form.name || form.name === suggested)) form.name = suggested = d.name;
    } catch {
      // A help, not a check: adding says what is wrong with the folder.
    }
  }

  function useApp(port: number) {
    form.kind = "app";
    form.port = `${port}`;
  }

  function siteParams(): SiteAddParams {
    return form.kind === "app"
      ? { name: form.name, root: "", proxy: parsePort(form.port) ?? undefined }
      : { name: form.name, root: form.root.trim(), server: form.server, ...(phpChoice ? { php: phpChoice } : {}) };
  }

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!ready || saving) return;
    saving = true;
    error = null;
    // A folder typed just now: serve its public part, not the whole project.
    const name = form.name;
    await looking;
    // It may have suggested another name, even one that is taken.
    if (!ready || form.name !== name) {
      saving = false;
      return;
    }
    const [method, params]: [string, SiteAddParams | SiteCreateParams] =
      form.kind === "new"
        ? [
            "sites.create",
            {
              name: form.name,
              template: form.template,
              folder: inFolder(form.parent, form.name),
              php: phpChoice,
              server: form.server,
            },
          ]
        : ["sites.add", siteParams()];
    try {
      const site = await (await daemon()).call<SiteInfo>(method, params);
      if (form.kind === "new") localStorage.setItem(PARENT, form.parent.trim());
      toast("ok", `${site.domain} is ready`);
      for (const w of site.warnings ?? []) toast("error", w);
      await Promise.all([refreshSites(), refreshServices()]).catch(() => {});
      added = site.name;
      box?.close();
    } catch (err) {
      // Closed meanwhile: nobody would see it here.
      if (box?.open) error = errorText(err);
      else toast("error", errorText(err));
    } finally {
      saving = false;
    }
  }
</script>

<dialog
  bind:this={box}
  onclose={() => onclose(added)}
  aria-labelledby="new-site-title"
  class="mx-auto mt-[10vh] w-[min(540px,calc(100vw-32px))] rounded-2xl border border-line-2 bg-panel p-0 text-fg shadow-2xl backdrop:bg-black/60"
>
  <form class="flex flex-col gap-5 p-6" onsubmit={save}>
    <h2 id="new-site-title" class="text-[22px] font-medium tracking-tight">New site</h2>
    <Segmented
      label="Serves"
      options={[
        { id: "folder", label: "A project folder" },
        { id: "new", label: "A new project" },
        { id: "app", label: "An app on a port" },
      ]}
      value={form.kind}
      disabled={saving}
      onchange={choose}
    />
    {#if form.kind === "folder"}
      <div>
        <label class="label" for="ns-root">Folder</label>
        <div class="flex gap-2">
          <input id="ns-root" class="field" bind:value={form.root} placeholder="C:\www\shop" required onchange={() => (looking = detect())} />
          <button type="button" class="btn shrink-0" onclick={pick}><FolderOpen class="size-4" /> Browse</button>
        </div>
        <div class="mt-1.5 flex min-h-5 flex-wrap items-center gap-x-3 gap-y-1 text-[13px] text-muted" role="status">
          {#if found?.port}
            {@const port = found.port}
            <span>{found.label} project. It runs its own server.</span>
            <button type="button" class="link" onclick={() => useApp(port)}>Use port {port}</button>
          {:else if found?.label}
            <span>{found.label}{found.php ? " project" : ""}.{found.root === found.folder ? "" : form.root.trim() !== found.root ? " All of it is served, private files too." : ` Only its ${found.root.split(/[\\/]/).pop()} folder is served.`}</span>
          {:else}
            <span>Choose the project folder. Javal Env finds the part to serve.</span>
          {/if}
        </div>
      </div>
    {:else if form.kind === "new"}
      <fieldset class="flex flex-col gap-2" disabled={saving}>
        <legend class="label">Start with</legend>
        {#each templates as t (t.id)}
          <label
            class="flex cursor-pointer gap-3 rounded-xl border p-3 {form.template === t.id ? 'border-fg/40 bg-lift' : 'border-line hover:border-line-2'}"
          >
            <input type="radio" name="template" class="mt-1 self-start" value={t.id} bind:group={form.template} />
            <span class="text-sm">
              <span class="font-medium">{t.name}</span>
              <span class="mt-0.5 block text-[13px] text-muted">{t.description}</span>
              {#each t.missing ?? [] as tool (tool)}
                <span class="mt-1 block text-[13px] text-warn">
                  Needs {tool} first.
                  <a class="link" href={tool === "composer" ? "#/plugins" : "#/modules"}>Install it</a>
                </span>
              {/each}
            </span>
          </label>
        {/each}
      </fieldset>
      <div>
        <label class="label" for="ns-parent">Create it in</label>
        <div class="flex gap-2">
          <input id="ns-parent" class="field" bind:value={form.parent} required spellcheck="false" />
          <button type="button" class="btn shrink-0" onclick={pick}><FolderOpen class="size-4" /> Browse</button>
        </div>
        {#if form.parent.trim()}
          <p class="mt-1.5 text-[13px] break-all text-muted">Makes the folder {inFolder(form.parent, form.name || "shop")}</p>
        {/if}
      </div>
    {:else}
      <div>
        <label class="label" for="ns-port">Port</label>
        <input id="ns-port" class="field w-32" bind:value={form.port} inputmode="numeric" placeholder="3000" required />
        <p class="mt-1.5 text-[13px] text-muted">The port your dev server prints, such as Vite, Next.js, Go or Django.</p>
      </div>
    {/if}
    <div>
      <label class="label" for="ns-name">Name</label>
      <input id="ns-name" class="field" bind:value={form.name} placeholder="shop" required aria-invalid={!nameOk || taken} spellcheck="false" autocomplete="off" />
      <p class="mt-1.5 text-[13px] {nameOk && !taken ? 'text-muted' : 'text-err'}">
        {#if taken}
          You already have a site named {form.name}.
        {:else if !nameOk}
          Use lowercase letters, digits and dashes.
        {:else}
          Opens at http://{form.name || "shop"}.test
        {/if}
      </p>
    </div>
    {#if form.kind !== "app"}
      <div class="grid grid-cols-2 gap-4">
        <div>
          <label class="label" for="ns-php">PHP</label>
          <select
            id="ns-php"
            class="field"
            value={phpChoice}
            onchange={(e) => {
              form.php = e.currentTarget.value;
              phpPicked = true;
            }}
          >
            {#each php as v (v)}<option value={v}>PHP {v}</option>{/each}
            {#if form.kind === "folder"}<option value="">Off, static files</option>{/if}
          </select>
        </div>
        <div>
          <label class="label" for="ns-server">Web server</label>
          <select id="ns-server" class="field" bind:value={form.server}>
            <option value="nginx">Nginx</option>
            <option value="apache">Apache, for .htaccess</option>
          </select>
        </div>
      </div>
    {/if}
    {#if saving && form.kind === "new"}
      <p class="text-[13px] text-muted" role="status">Downloading. This can take a few minutes; you can close this window meanwhile.</p>
    {/if}
    {#if error}<p class="selectable text-sm whitespace-pre-wrap text-err" role="alert">{error}</p>{/if}
    <div class="flex justify-end gap-2">
      <button type="button" class="btn" onclick={() => box?.close()}>Cancel</button>
      <button class="btn btn-primary" disabled={saving || !ready}>{form.kind === "new" ? (saving ? "Creating…" : "Create site") : saving ? "Adding…" : "Add site"}</button>
    </div>
  </form>
</dialog>
