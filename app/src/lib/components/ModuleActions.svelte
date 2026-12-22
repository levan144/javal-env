<script lang="ts">
  import { LoaderCircle, Play } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { parseSetting, rawOf, type RawSetting } from "../plugins";
  import { errorText, toast } from "../state.svelte";
  import type { ActionInfo, ActionResult, ModuleActions, SettingValue } from "../types";

  let { module, name }: { module: string; name: string } = $props();

  let actions = $state<ActionInfo[] | null>(null);
  let loadError = $state<string | null>(null);
  /** Form state per action, then per input. */
  let raw = $state<Record<string, Record<string, RawSetting>>>({});
  /** The action waiting for the user to answer its question. */
  let asking = $state<string | null>(null);
  let running = $state<string | null>(null);
  let results = $state<Record<string, ActionResult>>({});

  async function load() {
    try {
      const d = await daemon();
      const list = (await d.call<ModuleActions>("modules.actions", { module })).actions;
      raw = Object.fromEntries(list.map((a) => [a.id, Object.fromEntries(a.inputs.map((i) => [i.key, rawOf(i, i.default)]))]));
      actions = list;
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
  }

  $effect(() => {
    void load();
  });

  function checked(a: ActionInfo) {
    return a.inputs.map((i) => ({ i, r: parseSetting(i, raw[a.id]?.[i.key] ?? "") }));
  }

  async function run(a: ActionInfo, confirmed: boolean) {
    if (running !== null) return;
    const fields = checked(a);
    if (!fields.every(({ r }) => "value" in r)) return;
    if (a.confirm && !confirmed) {
      asking = a.id;
      return;
    }
    asking = null;
    running = a.id;
    const inputs: Record<string, SettingValue> = Object.fromEntries(
      fields.flatMap(({ i, r }) => ("value" in r ? [[i.key, r.value] as [string, SettingValue]] : [])),
    );
    try {
      const d = await daemon();
      const r = await d.call<ActionResult>("modules.run_action", { module, action: a.id, inputs, confirmed });
      results[a.id] = r;
      if (!r.ok) toast("error", `${a.label} failed${r.exit_code === null ? "" : ` (exit code ${r.exit_code})`}`);
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      running = null;
    }
  }
</script>

{#if loadError}
  <p class="selectable text-[13px] text-err" role="alert">{loadError}</p>
{:else if actions === null}
  <p class="text-[13px] text-muted">Loading actions…</p>
{:else if actions.length === 0}
  <p class="text-[13px] text-muted">{name} has no actions.</p>
{:else}
  <ul class="flex flex-col gap-3">
    {#each actions as a (a.id)}
      {@const fields = checked(a)}
      {@const valid = fields.every(({ r }) => "value" in r)}
      {@const result = results[a.id]}
      <li class="flex flex-col gap-2">
        <form
          class="flex flex-wrap items-end gap-3"
          onsubmit={(e) => {
            e.preventDefault();
            void run(a, false);
          }}
        >
          <div class="mr-auto min-w-48">
            <p class="text-sm font-medium">{a.label}</p>
            {#if a.description}<p class="text-[13px] text-muted">{a.description}</p>{/if}
            {#if a.requires_running}<p class="text-[13px] text-muted">Needs {a.service ?? "its service"} running.</p>{/if}
            {#if a.requires_stopped}<p class="text-[13px] text-muted">Needs {a.service ?? "its service"} stopped.</p>{/if}
          </div>
          {#each fields as { i, r } (i.key)}
            {@const id = `action-${module}-${a.id}-${i.key}`}
            <div class="flex flex-col gap-1">
              <label class="label" for={id}>{i.label || i.key}</label>
              {#if i.kind === "bool"}
                <input {id} type="checkbox" class="size-4 accent-accent" bind:checked={raw[a.id]![i.key] as boolean} />
              {:else if i.kind === "choice"}
                <select {id} class="field" bind:value={raw[a.id]![i.key]}>
                  {#each i.choices as c, ci (ci)}<option value={c}>{c}</option>{/each}
                </select>
              {:else}
                <input
                  {id}
                  class="field {i.kind === 'string' || i.kind === 'secret' ? '' : 'font-mono'}"
                  type={i.kind === "secret" ? "password" : "text"}
                  autocomplete="off"
                  bind:value={raw[a.id]![i.key]}
                  aria-invalid={"error" in r}
                  title={"error" in r ? r.error : i.description}
                />
              {/if}
            </div>
          {/each}
          <button class="btn" disabled={!valid || running !== null}>
            {#if running === a.id}<LoaderCircle class="size-4 animate-spin" />{:else}<Play class="size-4" />{/if}
            Run
          </button>
        </form>
        {#each fields as { i, r } (i.key)}
          {#if "error" in r}<p class="text-[13px] text-err">{i.label || i.key}: {r.error}</p>{/if}
        {/each}
        {#if asking === a.id}
          <div class="flex flex-wrap items-center justify-end gap-2 rounded-lg bg-panel px-3 py-2" role="alertdialog" aria-label="Confirm {a.label}">
            <span class="mr-auto text-[13px]">{a.confirm}</span>
            <button class="btn" onclick={() => (asking = null)}>Cancel</button>
            <button class="btn text-err" disabled={running !== null} onclick={() => run(a, true)}>Run {a.label}</button>
          </div>
        {/if}
        {#if result}
          <div class="flex flex-col gap-1">
            <p class="text-[13px] {result.ok ? 'text-muted' : 'text-err'}">
              {result.ok ? "Finished" : `Failed${result.exit_code === null ? "" : ` with exit code ${result.exit_code}`}`}
              in {(result.millis / 1000).toFixed(1)} s{result.truncated ? "; output cut to the last 64 KiB" : ""}
            </p>
            {#if result.output}
              <pre class="selectable max-h-60 overflow-auto rounded-lg bg-panel px-3 py-2 font-mono text-[13px]">{result.output}</pre>
            {/if}
          </div>
        {/if}
      </li>
    {/each}
  </ul>
{/if}
