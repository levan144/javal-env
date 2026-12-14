<script lang="ts">
  import { LoaderCircle, RotateCcw } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { changedSettings, parseSetting } from "../plugins";
  import { errorText, refreshServices, toast } from "../state.svelte";
  import type { ModuleSettings, SettingInfo, SettingValue } from "../types";

  let { module, name }: { module: string; name: string } = $props();

  let settings = $state<SettingInfo[] | null>(null);
  let loadError = $state<string | null>(null);
  /** Form text per key (checkboxes hold booleans). */
  let raw = $state<Record<string, string | boolean>>({});
  let saving = $state(false);

  function fill(list: SettingInfo[]) {
    settings = list;
    raw = Object.fromEntries(list.map((s) => [s.key, s.kind === "bool" ? s.value === true : String(s.value)]));
  }

  async function load() {
    try {
      const d = await daemon();
      fill((await d.call<ModuleSettings>("modules.settings", { module })).settings);
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
  }

  $effect(() => {
    void load();
  });

  const checked = $derived(
    (settings ?? []).map((s) => ({ s, r: parseSetting(s, raw[s.key] ?? "") })),
  );
  const valid = $derived(checked.every(({ r }) => "value" in r));
  const edits = $derived(
    Object.fromEntries(
      checked.flatMap(({ s, r }) => ("value" in r ? [[s.key, r.value] as [string, SettingValue]] : [])),
    ),
  );
  const changes = $derived(changedSettings(settings ?? [], edits));
  const dirty = $derived(Object.keys(changes).length > 0);

  async function save(e: SubmitEvent) {
    e.preventDefault();
    if (!valid || !dirty) return;
    saving = true;
    try {
      const d = await daemon();
      const r = await d.call<ModuleSettings>("modules.set_settings", { module, values: changes });
      fill(r.settings);
      const restarted = r.restarted.length > 0 ? `; restarted ${r.restarted.join(", ")}` : "";
      toast("ok", `${name} settings saved${restarted}`);
      for (const p of r.problems ?? []) toast("error", p);
      await refreshServices().catch(() => {});
    } catch (err) {
      toast("error", errorText(err));
    } finally {
      saving = false;
    }
  }

  function reset(s: SettingInfo) {
    raw[s.key] = s.kind === "bool" ? s.default === true : String(s.default);
  }
</script>

{#if loadError}
  <p class="selectable text-xs text-err" role="alert">{loadError}</p>
{:else if settings === null}
  <p class="text-xs text-muted">Loading settings…</p>
{:else if settings.length === 0}
  <p class="text-xs text-muted">{name} has no settings.</p>
{:else}
  <form class="flex flex-col gap-3" onsubmit={save}>
    <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
      {#each checked as { s, r } (s.key)}
        {@const id = `setting-${module}-${s.key}`}
        <div class="flex flex-col gap-1">
          <div class="flex items-center gap-1">
            <label class="label" for={id}>{s.label || s.key}</label>
            {#if String(raw[s.key]) !== String(s.default)}
              <button
                type="button"
                class="btn-icon size-5"
                title="Back to the default ({s.default})"
                aria-label="Reset {s.label || s.key} to its default"
                onclick={() => reset(s)}
              >
                <RotateCcw class="size-3" />
              </button>
            {/if}
          </div>
          {#if s.kind === "bool"}
            <input {id} type="checkbox" class="size-4 accent-accent" bind:checked={raw[s.key] as boolean} />
          {:else if s.kind === "choice"}
            <select {id} class="field" bind:value={raw[s.key]}>
              {#each s.choices as c, i (i)}<option value={c}>{c}</option>{/each}
            </select>
          {:else}
            <input
              {id}
              class="field {s.kind === 'string' ? '' : 'font-mono'}"
              inputmode={s.kind === "string" ? "text" : "numeric"}
              bind:value={raw[s.key]}
              aria-invalid={"error" in r}
              aria-describedby="{id}-help"
            />
          {/if}
          <p id="{id}-help" class="text-xs {'error' in r ? 'text-err' : 'text-muted'}">
            {"error" in r ? r.error : s.description}
          </p>
        </div>
      {/each}
    </div>
    <div class="flex items-center justify-end gap-2">
      <span class="text-xs text-muted">Running services restart to apply changes.</span>
      <button class="btn btn-primary" disabled={!valid || !dirty || saving}>
        {#if saving}<LoaderCircle class="size-4 animate-spin" />{/if}
        Save
      </button>
    </div>
  </form>
{/if}
