<script lang="ts">
  import { LoaderCircle, Plus, Search } from "@lucide/svelte";
  import { href, NEW } from "../route";
  import { toStart, toStop } from "../services";
  import { all, allServices, app } from "../state.svelte";

  let { onsearch }: { onsearch: () => void } = $props();
  const stops = $derived(toStop(app).length > 0);
  const possible = $derived(stops || toStart(app).length > 0);
  const keys = /Mac/.test(navigator.platform) ? "⌘ K" : "Ctrl K";
</script>

<header class="flex shrink-0 items-center gap-2.5 border-b border-line px-8 py-3">
  <button
    class="flex h-[38px] min-w-0 flex-[0_1_420px] items-center gap-2.5 rounded-[9px] border border-line bg-panel px-3 text-[15px] text-muted hover:border-line-2"
    onclick={onsearch}
    aria-keyshortcuts="Control+K Meta+K"
  >
    <Search class="size-[18px] shrink-0" strokeWidth={1.75} />
    <span class="truncate">Search or run a command</span>
    <kbd class="ml-auto shrink-0 font-mono text-xs">{keys}</kbd>
  </button>
  <div class="ml-auto flex gap-2.5" inert={!app.connected} class:opacity-50={!app.connected}>
    {#if possible || all.running}
      <button class="btn" disabled={all.running !== null} onclick={() => allServices(stops ? "stop" : "start")}>
        {#if all.running}
          <LoaderCircle class="size-4 animate-spin" />
          {all.running === "stop" ? "Stopping" : "Starting"}
        {:else}
          {stops ? "Stop all" : "Start all"}
        {/if}
      </button>
    {/if}
    <a class="btn btn-primary" href={href("sites", NEW)}><Plus class="size-4" /> New site</a>
  </div>
</header>
