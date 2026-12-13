<script lang="ts">
  import { Cpu, ExternalLink, Globe, MemoryStick, Server } from "@lucide/svelte";
  import ServiceActions from "../lib/components/ServiceActions.svelte";
  import Sparkline from "../lib/components/Sparkline.svelte";
  import StatusDot from "../lib/components/StatusDot.svelte";
  import { bytes, duration, percent, serviceLabel } from "../lib/format";
  import { latest, summary } from "../lib/model";
  import { app } from "../lib/state.svelte";

  /** Ten minutes of samples in the cards. */
  const WINDOW = 300;
  const totals = $derived(summary(app));
  const shown = $derived(app.services.filter((s) => s.module_enabled));
  const now = $state({ secs: Math.floor(Date.now() / 1000) });

  $effect(() => {
    const id = setInterval(() => (now.secs = Math.floor(Date.now() / 1000)), 1000);
    return () => clearInterval(id);
  });

  function recent(name: string, pick: "cpu_percent" | "memory_bytes"): number[] {
    return (app.metrics[name] ?? []).slice(-WINDOW).map((s) => s[pick]);
  }
</script>

<div class="flex flex-col gap-5 p-6">
  <header>
    <h1 class="text-lg font-semibold">Dashboard</h1>
    <p class="text-[13px] text-muted">What runs right now and what it costs.</p>
  </header>

  <section class="grid grid-cols-2 gap-3 lg:grid-cols-4" aria-label="Summary">
    <div class="card p-4">
      <div class="flex items-center gap-2 text-xs text-muted"><Server class="size-3.5" /> Services running</div>
      <div class="mt-1 text-2xl font-semibold tabular-nums">
        {totals.running}<span class="text-base text-muted">&nbsp;/&nbsp;{totals.total}</span>
      </div>
      {#if totals.failed}<div class="mt-0.5 text-xs text-err">{totals.failed} failed</div>{/if}
    </div>
    <div class="card p-4">
      <div class="flex items-center gap-2 text-xs text-muted"><Cpu class="size-3.5" /> CPU</div>
      <div class="mt-1 text-2xl font-semibold tabular-nums">{percent(totals.cpu)}</div>
      <div class="mt-0.5 text-xs text-muted">of this machine</div>
    </div>
    <div class="card p-4">
      <div class="flex items-center gap-2 text-xs text-muted"><MemoryStick class="size-3.5" /> Memory</div>
      <div class="mt-1 text-2xl font-semibold tabular-nums">{bytes(totals.memory)}</div>
      <div class="mt-0.5 text-xs text-muted">all services</div>
    </div>
    <div class="card p-4">
      <div class="flex items-center gap-2 text-xs text-muted"><Globe class="size-3.5" /> Sites</div>
      <div class="mt-1 text-2xl font-semibold tabular-nums">{app.sites.length}</div>
      <a href="#/sites" class="mt-0.5 text-xs text-accent hover:underline">Manage sites</a>
    </div>
  </section>

  <section aria-label="Services">
    <h2 class="mb-2 text-[13px] font-semibold">Services</h2>
    {#if shown.length === 0}
      <div class="card p-6 text-center text-[13px] text-muted">No modules are on yet.</div>
    {:else}
      <div class="grid grid-cols-1 gap-3 xl:grid-cols-2">
        {#each shown as s (s.name)}
          {@const l = s.status === "running" ? latest(app, s.name) : undefined}
          <article class="card flex items-center gap-4 p-4">
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2">
                <h3 class="truncate text-[13px] font-semibold">{serviceLabel(s.name)}</h3>
                {#if s.version}<span class="text-xs text-muted">{s.version}</span>{/if}
              </div>
              <div class="mt-1 flex items-center gap-3 whitespace-nowrap">
                <StatusDot status={s.status} />
                {#if s.ports.length}
                  <span class="text-xs text-muted tabular-nums">
                    {s.ports.length > 2 ? `${s.ports.length} workers` : `:${s.ports.join(", :")}`}
                  </span>
                {/if}
                {#if s.since && s.status === "running"}
                  <span class="text-xs text-muted">up {duration(now.secs - s.since)}</span>
                {/if}
              </div>
              {#if s.message}<p class="mt-1 truncate text-xs text-err" title={s.message}>{s.message}</p>{/if}
            </div>
            <div class="hidden flex-col items-end sm:flex">
              <Sparkline values={recent(s.name, "cpu_percent")} label="CPU of {s.name}" width={96} height={22} />
              <span class="text-[11px] text-muted tabular-nums">CPU {l ? percent(l.cpu_percent) : "–"}</span>
            </div>
            <div class="hidden flex-col items-end sm:flex">
              <Sparkline
                values={recent(s.name, "memory_bytes")}
                color="var(--chart-mem)"
                label="Memory of {s.name}"
                width={96}
                height={22}
              />
              <span class="text-[11px] text-muted tabular-nums">RAM {l ? bytes(l.memory_bytes) : "–"}</span>
            </div>
            <ServiceActions service={s} />
          </article>
        {/each}
      </div>
    {/if}
  </section>

  {#if app.sites.length}
    <section aria-label="Sites">
      <h2 class="mb-2 text-[13px] font-semibold">Sites</h2>
      <ul class="card divide-y divide-line">
        {#each app.sites.slice(0, 6) as site (site.name)}
          <li class="flex items-center gap-3 px-4 py-2.5 text-[13px]">
            <span class="font-medium">{site.domain}</span>
            <span class="truncate text-xs text-muted">{site.php ? `PHP ${site.php}` : "static"} · {site.server}</span>
            <a href={site.url} target="_blank" rel="noreferrer" class="btn-icon ml-auto" aria-label="Open {site.domain}">
              <ExternalLink class="size-3.5" />
            </a>
          </li>
        {/each}
      </ul>
    </section>
  {/if}
</div>
