<script lang="ts">
  import { Bug, X } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { LIMITS, parseLimit, withOffered } from "../php";
  import { errorText, toast } from "../state.svelte";
  import type { AvailableResult, AvailableTool, PhpInfo, PhpResult, PhpSetParams } from "../types";
  import Switch from "./Switch.svelte";

  /** Dialog with the limits and extensions of one PHP version, `8.4`. */
  let { php, onclose }: { php: string; onclose: () => void } = $props();

  let box: HTMLDialogElement | undefined = $state();
  let info = $state<PhpInfo | null>(null);
  let offered = $state<AvailableTool[]>([]);
  let limits = $state<Record<string, string>>({});
  let error = $state<string | null>(null);
  /** The switch or button at work; one change at a time. */
  let busy = $state<string | null>(null);

  const extensions = $derived(info ? withOffered(info.extensions, php, offered) : []);
  const xdebug = $derived(extensions.find((e) => e.name === "xdebug"));
  const parsed = $derived(LIMITS.map((l) => ({ ...l, value: parseLimit(limits[l.key] ?? "", l.min, l.max) })));
  const changed = $derived(parsed.filter((l) => l.value !== info?.[l.key]));

  function show(p: PhpInfo) {
    // Limits typed but not saved stay when a switch is used.
    for (const l of LIMITS) {
      if (!info || limits[l.key] === `${info[l.key]}`) limits[l.key] = `${p[l.key]}`;
    }
    info = p;
  }

  $effect(() => {
    box?.showModal();
    void daemon().then(async (d) => {
      try {
        const found = (await d.call<PhpResult>("php.list")).versions.find((v) => v.php === php);
        if (found) show(found);
        else error = `PHP ${php} is not installed.`;
      } catch (e) {
        error = errorText(e);
      }
      // More to turn on; without the registry the installed ones are enough.
      d.call<AvailableResult>("versions.available", {})
        .then((r) => (offered = r.tools))
        .catch(() => undefined);
    });
  });

  async function change(what: string, params: Omit<PhpSetParams, "php">) {
    busy = what;
    error = null;
    try {
      const p = await (await daemon()).call<PhpInfo>("php.set", { php, ...params });
      show(p);
      if (p.message) error = p.message;
      else toast("ok", `PHP ${php}: ${what} saved`);
    } catch (e) {
      error = errorText(e);
    } finally {
      busy = null;
    }
  }

  function save(e: SubmitEvent) {
    e.preventDefault();
    if (busy || !changed.length || parsed.some((l) => l.value === null)) return;
    void change("limits", Object.fromEntries(changed.map((l) => [l.key, l.value])));
  }
</script>

<dialog
  bind:this={box}
  {onclose}
  aria-labelledby="php-title"
  class="mx-auto mt-[6vh] max-h-[88vh] w-[min(640px,calc(100vw-32px))] overflow-y-auto rounded-2xl border border-line-2 bg-panel p-0 text-fg shadow-2xl backdrop:bg-black/60"
>
  <div class="flex flex-col gap-6 p-6">
    <header class="flex items-start justify-between gap-4">
      <div>
        <h2 id="php-title" class="text-[22px] font-medium tracking-tight">PHP {php}</h2>
        <p class="mt-1 text-[13px] text-muted">For every site on this version, and for php on the command line.</p>
      </div>
      <button type="button" class="btn-icon" onclick={() => box?.close()} aria-label="Close"><X class="size-4" /></button>
    </header>

    {#if error}<p class="selectable text-sm text-err" role="alert">{error}</p>{/if}

    {#if info}
      <section class="flex items-center gap-4 rounded-[14px] border border-line bg-panel-2 px-4 py-3.5">
        <Bug class="size-5 shrink-0 text-soft" />
        <div class="min-w-0 flex-1">
          <h3 class="text-[15px] font-medium">Xdebug</h3>
          <p class="text-[13px] text-muted">
            {#if busy === "xdebug"}
              {xdebug?.installed ? "Restarting PHP…" : "Downloading…"}
            {:else if xdebug?.on}
              Your editor listens on port 9003. Start with the Xdebug browser extension.
            {:else}
              Step through your code in VS Code or PhpStorm.{xdebug?.installed ? "" : " Downloaded when you turn it on."}
            {/if}
          </p>
        </div>
        <Switch
          checked={!!xdebug?.on}
          disabled={!!busy}
          label="Xdebug"
          onchange={(on) => void change("xdebug", { extensions: { xdebug: on } })}
        />
      </section>

      <form class="flex flex-col gap-3" onsubmit={save}>
        <h3 class="text-[15px] font-medium">Limits</h3>
        <div class="grid grid-cols-1 gap-4 sm:grid-cols-3">
          {#each parsed as l (l.key)}
            <div>
              <label class="label" for="php-{l.key}">{l.label}, {l.unit}</label>
              <input
                id="php-{l.key}"
                class="field"
                inputmode="numeric"
                autocomplete="off"
                bind:value={limits[l.key]}
                aria-invalid={l.value === null}
              />
              <p class="mt-1.5 text-[13px] {l.value === null ? 'text-err' : 'text-muted'}">
                {#if l.value === null}From {l.min} to {l.max}{:else if l.key === "max_seconds"}0 means no limit{/if}
              </p>
            </div>
          {/each}
        </div>
        {#if changed.length}
          <div class="flex justify-end">
            <button class="btn btn-primary" disabled={!!busy || parsed.some((l) => l.value === null)}>
              {busy === "limits" ? "Saving…" : "Save limits"}
            </button>
          </div>
        {/if}
      </form>

      <section class="flex flex-col gap-3">
        <h3 class="text-[15px] font-medium">Extensions</h3>
        <ul class="grid grid-cols-1 gap-x-6 sm:grid-cols-2">
          {#each extensions.filter((e) => e.name !== "xdebug") as e (e.name)}
            <li class="flex h-11 items-center justify-between gap-3 border-b border-line">
              <span class="truncate font-mono text-[13px]">
                {e.name}
                {#if busy === e.name && !e.installed}
                  <span class="font-sans text-muted">downloading…</span>
                {:else if !e.installed}
                  <span class="font-sans text-muted">download</span>
                {/if}
              </span>
              <Switch
                checked={e.on}
                disabled={!!busy}
                label={e.name}
                onchange={(on) => void change(e.name, { extensions: { [e.name]: on } })}
              />
            </li>
          {/each}
        </ul>
      </section>

      <p class="text-[13px] text-muted">
        Other settings go in <span class="selectable font-mono break-all text-soft">{info.custom_ini}</span>. They win over
        the ones here, after a restart of PHP.
      </p>
    {:else if !error}
      <p class="text-[13px] text-muted">Loading…</p>
    {/if}
  </div>
</dialog>
