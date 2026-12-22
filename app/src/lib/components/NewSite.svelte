<script lang="ts">
  import { FolderOpen } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { isSiteName, parsePort } from "../sites";
  import { app, errorText, refreshServices, refreshSites, toast } from "../state.svelte";
  import type { SiteAddParams, SiteDetected, SiteInfo } from "../types";
  import Segmented from "./Segmented.svelte";

  /** Dialog that adds a site. `onclose` gets the new site's name, or null. */
  let { php, onclose }: { php: string[]; onclose: (added: string | null) => void } = $props();

  const form = $state({ kind: "folder" as "folder" | "app", name: "", root: "", php: "", server: "nginx", port: "" });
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
  const ready = $derived(
    isSiteName(form.name) && !taken && (form.kind === "folder" ? !!form.root.trim() : parsePort(form.port) !== null),
  );

  $effect(() => {
    box?.showModal();
  });

  async function pick() {
    try {
      const dir = await (await daemon()).pickFolder();
      if (!dir) return;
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
    const params: SiteAddParams =
      form.kind === "app"
        ? { name: form.name, root: "", proxy: parsePort(form.port) ?? undefined }
        : { name: form.name, root: form.root.trim(), server: form.server, ...(phpChoice ? { php: phpChoice } : {}) };
    try {
      const site = await (await daemon()).call<SiteInfo>("sites.add", params);
      toast("ok", `${site.domain} is ready`);
      for (const w of site.warnings ?? []) toast("error", w);
      await Promise.all([refreshSites(), refreshServices()]).catch(() => {});
      added = site.name;
      box?.close();
    } catch (err) {
      error = errorText(err);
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
        { id: "app", label: "An app on a port" },
      ]}
      value={form.kind}
      onchange={(k) => (form.kind = k)}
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
    {#if form.kind === "folder"}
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
            <option value="">Off, static files</option>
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
    {#if error}<p class="selectable text-sm text-err" role="alert">{error}</p>{/if}
    <div class="flex justify-end gap-2">
      <button type="button" class="btn" onclick={() => box?.close()}>Cancel</button>
      <button class="btn btn-primary" disabled={saving || !ready}>{saving ? "Adding…" : "Add site"}</button>
    </div>
  </form>
</dialog>
