<script lang="ts">
  import { ScrollText, SlidersHorizontal, TriangleAlert } from "@lucide/svelte";
  import LogView from "../lib/components/LogView.svelte";
  import PhpSettings from "../lib/components/PhpSettings.svelte";
  import ServiceActions from "../lib/components/ServiceActions.svelte";
  import StateDot from "../lib/components/StateDot.svelte";
  import { memory, percent, serviceLabel } from "../lib/format";
  import ServiceTile from "../lib/components/ServiceTile.svelte";
  import Switch from "../lib/components/Switch.svelte";
  import { latest } from "../lib/model";
  import { idleChoices, idleLabel } from "../lib/ondemand";
  import { href, type Route } from "../lib/route";
  import { shownServices, stateText, tone } from "../lib/services";
  import { confirmed, daemon } from "../lib/daemon";
  import { app, setOnDemand, setVersion } from "../lib/state.svelte";
  import type { ModuleInfo, ServiceInfo } from "../lib/types";
  import { upgradesData, versionChoices } from "../lib/versions";

  let { route }: { route: Route } = $props();
  /** The service whose log is open; a part of the address, so links lead to it. */
  const logOf = $derived(route.detail);
  let busy = $state<Record<string, boolean>>({});

  async function onDemand(name: string, enabled: boolean, idle?: number) {
    busy[name] = true;
    try {
      await setOnDemand(name, enabled, idle);
    } finally {
      busy[name] = false;
    }
  }

  let modules = $state<ModuleInfo[]>([]);
  $effect(() => {
    // Without the list there is only no version to choose.
    void daemon()
      .then((d) => d.call<{ modules: ModuleInfo[] }>("modules.list"))
      .then((r) => (modules = r.modules))
      .catch(() => undefined);
  });

  async function useVersion(s: ServiceInfo, select: HTMLSelectElement) {
    const version = select.value;
    const question = `Move ${serviceLabel(s.name)} to ${version}? Your databases move with it and cannot go back to ${s.data_version}.`;
    if (!upgradesData(s.data_version, version) || (await confirmed(question))) {
      busy[s.name] = true;
      await setVersion(s.name, version);
      busy[s.name] = false;
    }
    // Show what holds now, also after a refusal.
    select.value = app.services.find((x) => x.name === s.name)?.chosen_version ?? "";
  }
  /** The PHP version whose settings are open. */
  let phpOpen = $state<string | null>(null);

  const shown = $derived(shownServices(app));
  const hidden = $derived(app.services.length - shown.length);
</script>

<div class="page flex min-h-full flex-col gap-5">
  <header>
    <h1 class="title">Services</h1>
    <p class="mt-1.5 text-soft">
      Start, stop and watch each service. Any service with a port can run on
      demand: it sleeps until something asks for it, and stops again when nobody uses it.
      {#if hidden}{hidden} more belong to modules that are off.{/if}
    </p>
  </header>

  <div class="card relative overflow-x-auto">
    <table class="w-full text-sm">
      <thead class="text-left text-[13px] text-muted">
        <tr>
          <th class="px-5 pt-3.5 pb-2.5 font-normal">Service</th>
          <th class="px-3 pt-3.5 pb-2.5 font-normal">On demand</th>
          <th class="hidden px-3 pt-3.5 pb-2.5 text-right font-normal lg:table-cell">CPU</th>
          <th class="px-3 pt-3.5 pb-2.5 text-right font-normal">Memory</th>
          <th class="px-5 pt-3.5 pb-2.5"><span class="sr-only">Actions</span></th>
        </tr>
      </thead>
      <tbody class="divide-y divide-line border-t border-line">
        {#each shown as s (s.name)}
          {@const l = s.status === "running" ? latest(app, s.name) : undefined}
          {@const versions = versionChoices(modules.find((m) => m.id === s.module)?.installed ?? [], s.chosen_version, s.version)}
          {@const why = app.startErrors[s.name] ?? s.message}
          <tr class:bg-accent-soft={logOf === s.name}>
            <td class="w-full max-w-0 min-w-52 px-5 py-2.5">
              <div class="flex items-center gap-3.5">
                <ServiceTile name={s.name} lit={s.status === "running"} />
                <div class="min-w-0">
                  <div class="truncate text-[15px] font-medium">
                    {serviceLabel(s.name)}
                    {#if versions.length && !s.name.startsWith("php-")}
                      <select
                        class="ml-1 cursor-pointer rounded-md bg-transparent text-[13px] font-normal text-muted hover:text-fg"
                        value={s.chosen_version ?? ""}
                        disabled={!!busy[s.name]}
                        onchange={(e) => void useVersion(s, e.currentTarget)}
                        aria-label="Version of {serviceLabel(s.name)}"
                        title="Version it runs; a running service restarts on a new one"
                      >
                        {#each versions as v (v.value)}<option value={v.value}>{v.label}</option>{/each}
                      </select>
                    {:else if s.version}<span class="ml-1 text-[13px] font-normal text-muted">{s.version}</span>{/if}
                  </div>
                  <div class="flex items-center gap-2 text-[13px] text-muted">
                    <StateDot tone={tone(app, s)} /><span class="truncate">{stateText(app, s)}</span>
                  </div>
                  {#if why}<div class="selectable line-clamp-2 text-[13px] text-warn" title={why}>{why}</div>{/if}
                </div>
              </div>
            </td>
            <td class="px-3 py-2.5">
              {#if s.on_demand_capable || s.on_demand}
                <div class="flex flex-wrap items-center gap-2">
                  <Switch
                    checked={!!s.on_demand}
                    disabled={!!busy[s.name]}
                    title="Start on the first request or connection, stop when idle"
                    label="Run {serviceLabel(s.name)} on demand"
                    onchange={(on) => void onDemand(s.name, on)}
                  />
                  {#if s.on_demand}
                    <select
                      class="field h-8 w-28 px-2 text-[13px]"
                      value={s.on_demand.idle_minutes}
                      disabled={!!busy[s.name]}
                      onchange={(e) => void onDemand(s.name, true, Number(e.currentTarget.value))}
                      aria-label="Idle time before {serviceLabel(s.name)} stops"
                      title="Stops after this long without requests or connections"
                    >
                      {#each idleChoices(s.on_demand.idle_minutes) as m (m)}
                        <option value={m}>{idleLabel(m)} idle</option>
                      {/each}
                    </select>
                    {#if !s.on_demand.active}
                      <span
                        class="text-warn"
                        title={s.message ??
                          "Nothing can wake it now: a version must be installed, and web servers need the front proxy."}
                      >
                        <TriangleAlert class="size-4" aria-label="Cannot wake now" />
                      </span>
                    {/if}
                  {/if}
                </div>
              {:else}
                <span class="text-muted">–</span>
              {/if}
            </td>
            <td class="hidden px-3 py-2.5 text-right whitespace-nowrap tabular-nums lg:table-cell">{l ? percent(l.cpu_percent) : "–"}</td>
            <td class="px-3 py-2.5 text-right whitespace-nowrap tabular-nums">{l ? memory(l.memory_bytes) : "–"}</td>
            <td class="py-2.5 pr-5 pl-2">
              <div class="flex items-center justify-end gap-1">
                {#if s.name.startsWith("php-")}
                  <button
                    class="btn-icon"
                    onclick={() => (phpOpen = s.name.slice(4))}
                    title="Limits, extensions and Xdebug"
                    aria-label="Settings of {serviceLabel(s.name)}"
                  >
                    <SlidersHorizontal class="size-4" />
                  </button>
                {/if}
                <button
                  class="btn-icon"
                  onclick={() => (location.hash = href("services", logOf === s.name ? undefined : s.name))}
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
          <tr><td colspan="5" class="px-4 py-6 text-center text-muted">No modules are on yet.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>

  {#if logOf}
    <div class="flex h-96 flex-col" {@attach (el) => el.scrollIntoView({ block: "nearest" })}>
      <LogView service={logOf} onclose={() => (location.hash = href("services"))} />
    </div>
  {/if}
</div>

{#if phpOpen}<PhpSettings php={phpOpen} onclose={() => (phpOpen = null)} />{/if}
