<script lang="ts">
  import { Play, RotateCw, Square } from "@lucide/svelte";
  import { serviceLabel } from "../format";
  import { serviceAction } from "../state.svelte";
  import type { ServiceInfo } from "../types";

  let { service }: { service: ServiceInfo } = $props();
  let busy = $state(false);
  const live = $derived(service.status === "running" || service.status === "restarting");
  const settling = $derived(service.status === "stopping");

  async function run(action: "start" | "stop" | "restart") {
    busy = true;
    try {
      await serviceAction(action, service.name);
    } finally {
      busy = false;
    }
  }
</script>

<div class="flex items-center gap-0.5">
  {#if live}
    <button
      class="btn-icon"
      disabled={busy || settling}
      onclick={() => run("restart")}
      title="Restart"
      aria-label="Restart {serviceLabel(service.name)}"
    >
      <RotateCw class="size-4 {busy ? 'animate-spin' : ''}" />
    </button>
    <button
      class="btn-icon"
      disabled={busy || settling}
      onclick={() => run("stop")}
      title="Stop"
      aria-label="Stop {serviceLabel(service.name)}"
    >
      <Square class="size-3.5" />
    </button>
  {:else}
    <button
      class="btn-icon"
      disabled={busy || settling || !service.module_enabled}
      onclick={() => run("start")}
      title={service.module_enabled ? "Start" : "Turn the module on first"}
      aria-label="Start {serviceLabel(service.name)}"
    >
      <Play class="size-4 {busy ? 'animate-pulse' : ''}" />
    </button>
  {/if}
</div>
