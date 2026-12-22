<script lang="ts">
  import { X } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { serviceLabel } from "../format";
  import { errorText } from "../state.svelte";

  let { service, onclose }: { service: string; onclose: () => void } = $props();

  /** Lines kept in view; older ones scroll away. */
  const KEEP = 2000;
  let lines = $state<string[]>([]);
  let error = $state<string | null>(null);
  let box: HTMLDivElement | undefined = $state();
  let stick = true;

  $effect(() => {
    const name = service;
    lines = [];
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
    void lines.length;
    if (box && stick) box.scrollTop = box.scrollHeight;
  });

  function onscroll() {
    if (box) stick = box.scrollHeight - box.scrollTop - box.clientHeight < 24;
  }
</script>

<section class="card flex min-h-0 flex-col">
  <header class="flex items-center justify-between border-b border-line px-3 py-2">
    <h3 class="text-sm font-semibold">{serviceLabel(service)} log</h3>
    <button class="btn-icon" onclick={onclose} aria-label="Close log"><X class="size-4" /></button>
  </header>
  <div
    bind:this={box}
    {onscroll}
    class="selectable min-h-0 flex-1 overflow-auto bg-panel-2 px-3 py-2 font-mono text-[13px] leading-5 whitespace-pre"
  >
    {#if error}
      <p class="text-err">{error}</p>
    {:else if lines.length === 0}
      <p class="text-muted">The log is empty.</p>
    {:else}
      {#each lines as line, i (i)}
        <div>{line}</div>
      {/each}
    {/if}
  </div>
</section>
