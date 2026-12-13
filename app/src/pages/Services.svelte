<script lang="ts">
  import { ScrollText } from "@lucide/svelte";
  import LogView from "../lib/components/LogView.svelte";
  import ServiceActions from "../lib/components/ServiceActions.svelte";
  import StatusDot from "../lib/components/StatusDot.svelte";
  import { bytes, percent, serviceLabel } from "../lib/format";
  import { latest } from "../lib/model";
  import { app } from "../lib/state.svelte";

  let logOf = $state<string | null>(null);
  const shown = $derived(app.services.filter((s) => s.module_enabled));
  const hidden = $derived(app.services.length - shown.length);
</script>

<div class="flex h-full min-h-0 flex-col gap-4 p-6">
  <header>
    <h1 class="text-lg font-semibold">Services</h1>
    <p class="text-[13px] text-muted">
      Start, stop and watch each service.
      {#if hidden}{hidden} more belong to modules that are off.{/if}
    </p>
  </header>

  <div class="card overflow-hidden">
    <table class="w-full text-[13px]">
      <thead class="bg-panel-2 text-left text-xs text-muted">
        <tr>
          <th class="px-4 py-2 font-medium">Service</th>
          <th class="px-4 py-2 font-medium">Status</th>
          <th class="px-4 py-2 font-medium">Version</th>
          <th class="px-4 py-2 font-medium">Ports</th>
          <th class="px-4 py-2 text-right font-medium">CPU</th>
          <th class="px-4 py-2 text-right font-medium">Memory</th>
          <th class="px-4 py-2"><span class="sr-only">Actions</span></th>
        </tr>
      </thead>
      <tbody class="divide-y divide-line">
        {#each shown as s (s.name)}
          {@const l = s.status === "running" ? latest(app, s.name) : undefined}
          <tr class:bg-accent-soft={logOf === s.name}>
            <td class="px-4 py-2.5 font-medium">{serviceLabel(s.name)}</td>
            <td class="px-4 py-2.5">
              <StatusDot status={s.status} />
              {#if s.message}<div class="mt-0.5 max-w-xs truncate text-xs text-err" title={s.message}>{s.message}</div>{/if}
            </td>
            <td class="px-4 py-2.5 text-muted">{s.version ?? "not installed"}</td>
            <td class="px-4 py-2.5 text-muted tabular-nums">{s.ports.join(", ")}</td>
            <td class="px-4 py-2.5 text-right tabular-nums">{l ? percent(l.cpu_percent) : "–"}</td>
            <td class="px-4 py-2.5 text-right tabular-nums">{l ? bytes(l.memory_bytes) : "–"}</td>
            <td class="px-2 py-2.5">
              <div class="flex items-center justify-end gap-0.5">
                <button
                  class="btn-icon"
                  onclick={() => (logOf = logOf === s.name ? null : s.name)}
                  title="Log"
                  aria-label="Show log of {serviceLabel(s.name)}"
                  aria-pressed={logOf === s.name}
                >
                  <ScrollText class="size-4" />
                </button>
                <ServiceActions service={s} />
              </div>
            </td>
          </tr>
        {:else}
          <tr><td colspan="7" class="px-4 py-6 text-center text-muted">No modules are on yet.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>

  {#if logOf}
    <div class="flex min-h-64 flex-1 flex-col">
      <LogView service={logOf} onclose={() => (logOf = null)} />
    </div>
  {/if}
</div>
