<script lang="ts">
  import { Search, X } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { serviceLabel } from "../format";
  import { errorText } from "../state.svelte";

  let { service, onclose }: { service: string; onclose: () => void } = $props();

  /** Lines kept in view; older ones scroll away. */
  const KEEP = 2000;
  let lines = $state<string[]>([]);
  let error = $state<string | null>(null);
  /**
   * What to look for in the whole log, and the lines that had it then. New
   * lines do not join them: clear the search to follow the log again.
   */
  let query = $state("");
  let found = $state<string[] | null>(null);
  let searchError = $state<string | null>(null);
  const wanted = $derived(query.trim());
  const shown = $derived(found ?? lines);
  let box: HTMLDivElement | undefined = $state();
  let stick = true;

  $effect(() => {
    const name = service;
    lines = [];
    found = null;
    error = null;
    let stop: (() => void) | undefined;
    let gone = false;
    daemon()
      .then((d) =>
        d.followLog(
          name,
          200,
          (b) => {
            lines.push(...b.lines);
            if (lines.length > KEEP) lines.splice(0, lines.length - KEEP);
          },
          (message) => (error = message),
        ),
      )
      .then((s) => (gone ? s() : (stop = s)))
      .catch((e) => (error = errorText(e)));
    return () => {
      gone = true;
      stop?.();
    };
  });

  $effect(() => {
    const [name, search] = [service, wanted];
    searchError = null;
    if (!search) {
      found = null;
      return;
    }
    let gone = false;
    // The daemon reads the whole log for this, so wait for a pause.
    const wait = setTimeout(async () => {
      try {
        const d = await daemon();
        const r = await d.call<{ lines: string[] }>("services.logs", { service: name, search, lines: KEEP });
        if (!gone) found = r.lines;
      } catch (e) {
        if (!gone) searchError = errorText(e);
      }
    }, 250);
    return () => {
      gone = true;
      clearTimeout(wait);
    };
  });

  $effect(() => {
    void shown.length;
    if (box && stick) box.scrollTop = box.scrollHeight;
  });

  function onscroll() {
    if (box) stick = box.scrollHeight - box.scrollTop - box.clientHeight < 24;
  }
</script>

<section class="card flex min-h-0 flex-col">
  <header class="flex items-center gap-3 border-b border-line px-3 py-2">
    <h3 class="flex-1 text-sm font-semibold">{serviceLabel(service)} log</h3>
    <label class="relative">
      <Search class="pointer-events-none absolute top-1/2 left-2.5 size-4 -translate-y-1/2 text-muted" />
      <input class="field w-56 pl-8" type="search" bind:value={query} placeholder="Search the log" aria-label="Search the {serviceLabel(service)} log" />
    </label>
    <button class="btn-icon" onclick={onclose} aria-label="Close log"><X class="size-4" /></button>
  </header>
  <div
    bind:this={box}
    {onscroll}
    class="selectable min-h-0 flex-1 overflow-auto bg-panel-2 px-3 py-2 font-mono text-[13px] leading-5 whitespace-pre"
  >
    {#if error ?? searchError}
      <p class="text-err">{searchError ?? error}</p>
    {:else if shown.length === 0}
      <p class="text-muted">{found ? `Nothing in the log has "${query.trim()}".` : "The log is empty."}</p>
    {:else}
      {#each shown as line, i (i)}
        <div>{line}</div>
      {/each}
    {/if}
  </div>
</section>
