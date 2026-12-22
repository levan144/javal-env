<script lang="ts">
  import { Download, Upload } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { dumpName, memory, serviceLabel } from "../format";
  import { errorText, toast } from "../state.svelte";
  import type { DbExported, DbImported, DbInfo, DbListResult } from "../types";

  /** The databases of a running server; loads again when `version` changes. */
  let { service, version }: { service: string; version: unknown } = $props();

  let databases = $state<DbInfo[] | null>(null);
  let error = $state<string | null>(null);
  /** The database at work and what is done with it; one at a time. */
  let busy = $state<{ name: string; what: "Exporting" | "Importing" } | null>(null);

  async function load() {
    try {
      databases = (await (await daemon()).call<DbListResult>("db.list", { service })).databases;
      error = null;
    } catch (e) {
      error = errorText(e);
    }
  }

  $effect(() => {
    void version;
    void load();
  });

  async function exportTo(database: string) {
    try {
      const d = await daemon();
      const file = await d.saveDump(dumpName(database, new Date()));
      if (!file) return;
      busy = { name: database, what: "Exporting" };
      // The system's dialog has asked before it gives the name of a file
      // that exists.
      const r = await d.call<DbExported>("db.export", { service, database, file, replace: true });
      toast("ok", `${database} saved to ${r.file} (${memory(r.bytes)})`);
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      busy = null;
    }
  }

  async function importInto(database: string) {
    try {
      const d = await daemon();
      const file = await d.pickDump();
      if (!file) return;
      const question = `Import ${file} into ${database}? Tables that are also in the file are usually replaced. Import only files you trust: they can do anything on ${serviceLabel(service)}.`;
      if (!(await d.confirm(question))) return;
      busy = { name: database, what: "Importing" };
      const r = await d.call<DbImported>("db.import", { service, database, file });
      toast("ok", `Imported. ${database} has ${r.tables} ${r.tables === 1 ? "table" : "tables"} now`);
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      busy = null;
      void load();
    }
  }
</script>

<div class="border-t border-line px-4 py-2 text-sm">
  {#if error}
    <p class="selectable py-1 text-[13px] text-err" role="alert">{error}</p>
  {:else if !databases}
    <p class="py-1 text-[13px] text-muted">Loading databases…</p>
  {:else if databases.length === 0}
    <p class="py-1 text-[13px] text-muted">No databases yet.</p>
  {:else}
    <ul>
      {#each databases as db (db.name)}
        <li class="flex items-center gap-3 py-1">
          <span class="selectable min-w-0 flex-1 truncate" title={db.name}>{db.name}</span>
          <span class="text-[13px] text-muted" aria-live="polite">
            {busy?.name === db.name ? `${busy.what}…` : memory(db.size_bytes)}
          </span>
          <button class="btn" disabled={!!busy} onclick={() => exportTo(db.name)} aria-label="Export {db.name}">
            <Download class="size-4" /> Export
          </button>
          <button class="btn" disabled={!!busy} onclick={() => importInto(db.name)} aria-label="Import into {db.name}">
            <Upload class="size-4" /> Import
          </button>
        </li>
      {/each}
    </ul>
  {/if}
</div>
