<script lang="ts">
  import { LoaderCircle, Plus, RotateCcw, Trash2 } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { changedSettings, newRow, parseSetting, rawOf, type RawRow, type RawSetting } from "../plugins";
  import { errorText, refreshServices, toast } from "../state.svelte";
  import type { ModuleSettings, SettingInfo, SettingValue } from "../types";

  let { module, name }: { module: string; name: string } = $props();

  let settings = $state<SettingInfo[] | null>(null);
  let loadError = $state<string | null>(null);
  /** Form state per key: text, a checkbox, or the rows of a list. */
  let raw = $state<Record<string, RawSetting>>({});
  let saving = $state(false);

  function fill(list: SettingInfo[]) {
    settings = list;
    raw = Object.fromEntries(list.map((s) => [s.key, rawOf(s, s.value)]));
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
    raw[s.key] = rawOf(s, s.default);
  }

  function rows(key: string): RawRow[] {
    const r = raw[key];
    return Array.isArray(r) ? r : [];
  }

  function addRow(s: SettingInfo) {
    raw[s.key] = [...rows(s.key), newRow(s)];
  }

  function removeRow(key: string, i: number) {
    raw[key] = rows(key).filter((_, j) => j !== i);
  }

  const isDefault = (s: SettingInfo) => {
    const r = parseSetting(s, raw[s.key] ?? "");
    return "value" in r && Object.keys(changedSettings([{ ...s, value: s.default }], { [s.key]: r.value })).length === 0;
  };
</script>

{#if loadError}
  <p class="selectable text-[13px] text-err" role="alert">{loadError}</p>
{:else if settings === null}
  <p class="text-[13px] text-muted">Loading settings…</p>
{:else if settings.length === 0}
  <p class="text-[13px] text-muted">{name} has no settings.</p>
{:else}
  <form class="flex flex-col gap-3" onsubmit={save}>
    <div class="grid grid-cols-1 gap-3 md:grid-cols-2">
      {#each checked as { s, r } (s.key)}
        {@const id = `setting-${module}-${s.key}`}
        <div class="flex flex-col gap-1 {s.kind === 'list' ? 'md:col-span-2' : ''}">
          <div class="flex items-center gap-1">
            <label class="label" for={id}>{s.label || s.key}</label>
            {#if !isDefault(s)}
              <button
                type="button"
                class="btn-icon size-5"
                title={s.kind === "list" || s.kind === "secret" ? "Back to the default" : `Back to the default (${s.default})`}
                aria-label="Reset {s.label || s.key} to its default"
                onclick={() => reset(s)}
              >
                <RotateCcw class="size-3" />
              </button>
            {/if}
          </div>
          {#if s.kind === "bool"}
            <input {id} type="checkbox" class="size-4 accent-accent" bind:checked={raw[s.key] as boolean} />
          {:else if s.kind === "list"}
            {@const fields = s.fields ?? []}
            <div {id} class="flex flex-col gap-2" role="group" aria-describedby="{id}-help">
              {#if rows(s.key).length === 0}
                <p class="text-[13px] text-muted">None yet.</p>
              {:else}
                <table class="w-full text-sm">
                  <thead>
                    <tr class="text-left text-[13px] text-muted">
                      {#each fields as f (f.key)}<th class="pb-1 pr-2 font-medium">{f.label || f.key}</th>{/each}
                      <th class="w-8"><span class="sr-only">Remove</span></th>
                    </tr>
                  </thead>
                  <tbody>
                    {#each rows(s.key) as row, i (i)}
                      <tr>
                        {#each fields as f (f.key)}
                          {@const label = `${f.label || f.key}, item ${i + 1}`}
                          <td class="py-0.5 pr-2">
                            {#if f.kind === "bool"}
                              <input type="checkbox" class="size-4 accent-accent" aria-label={label} bind:checked={row[f.key] as boolean} />
                            {:else if f.kind === "choice"}
                              <select class="field" aria-label={label} bind:value={row[f.key]}>
                                {#each f.choices as c, ci (ci)}<option value={c}>{c}</option>{/each}
                              </select>
                            {:else}
                              <input
                                class="field w-full {f.kind === 'int' ? 'font-mono' : ''}"
                                type={f.kind === "secret" ? "password" : "text"}
                                autocomplete="off"
                                aria-label={label}
                                bind:value={row[f.key]}
                              />
                            {/if}
                          </td>
                        {/each}
                        <td class="py-0.5">
                          <button
                            type="button"
                            class="btn-icon size-7"
                            aria-label="Remove item {i + 1}"
                            onclick={() => removeRow(s.key, i)}
                          >
                            <Trash2 class="size-3.5" />
                          </button>
                        </td>
                      </tr>
                    {/each}
                  </tbody>
                </table>
              {/if}
              <div>
                <button
                  type="button"
                  class="btn"
                  disabled={rows(s.key).length >= (s.max_items ?? 100)}
                  onclick={() => addRow(s)}
                >
                  <Plus class="size-4" /> Add
                </button>
              </div>
            </div>
          {:else if s.kind === "choice"}
            <select {id} class="field" bind:value={raw[s.key]}>
              {#each s.choices as c, i (i)}<option value={c}>{c}</option>{/each}
            </select>
          {:else}
            <input
              {id}
              class="field {s.kind === 'string' || s.kind === 'secret' ? '' : 'font-mono'}"
              type={s.kind === "secret" ? "password" : "text"}
              autocomplete="off"
              inputmode={s.kind === "string" || s.kind === "secret" ? "text" : "numeric"}
              bind:value={raw[s.key]}
              aria-invalid={"error" in r}
              aria-describedby="{id}-help"
            />
          {/if}
          <p id="{id}-help" class="text-[13px] {'error' in r ? 'text-err' : 'text-muted'}">
            {"error" in r ? r.error : s.description}
          </p>
        </div>
      {/each}
    </div>
    <div class="flex items-center justify-end gap-2">
      <span class="text-[13px] text-muted">Running services restart to apply changes.</span>
      <button class="btn btn-primary" disabled={!valid || !dirty || saving}>
        {#if saving}<LoaderCircle class="size-4 animate-spin" />{/if}
        Save
      </button>
    </div>
  </form>
{/if}
