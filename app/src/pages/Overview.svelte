<script lang="ts">
  import { Download, ExternalLink, LoaderCircle, TriangleAlert } from "@lucide/svelte";
  import Segmented from "../lib/components/Segmented.svelte";
  import ServiceSwitch from "../lib/components/ServiceSwitch.svelte";
  import ServiceTile from "../lib/components/ServiceTile.svelte";
  import Sparkline from "../lib/components/Sparkline.svelte";
  import StateDot from "../lib/components/StateDot.svelte";
  import UsageChart from "../lib/components/UsageChart.svelte";
  import { daemon } from "../lib/daemon";
  import { memory, memoryParts, serviceLabel } from "../lib/format";
  import { latest, recentMemory, summary } from "../lib/model";
  import { problems, type Fix } from "../lib/problems";
  import { href, NEW } from "../lib/route";
  import { KIND_LABEL, kindColor, kindOf, ownSites, portsInUse, shownServices, siteState, stateText } from "../lib/services";
  import { app, errorText, installUpdate, serviceAction, toast } from "../lib/state.svelte";
  import type { HostsStatus, ModuleInfo, NewestResult, ProxyStatus, TlsStatus } from "../lib/types";
  import { usage, type Metric } from "../lib/usage";

  const SITES = 5;

  let metric = $state<Metric>("memory");
  let hosts = $state<HostsStatus | null>(null);
  let tls = $state<TlsStatus | null>(null);
  let proxy = $state<ProxyStatus | null>(null);
  let modules = $state<ModuleInfo[]>([]);
  let fixing = $state<string | null>(null);
  let now = $state(Date.now());
  let newest = $state<NewestResult | null>(null);

  const services = $derived(shownServices(app));
  const totals = $derived(summary(app));
  const memoryNow = $derived(memoryParts(totals.memory));
  const sites = $derived(ownSites(app));
  const issues = $derived(problems(app, hosts, tls));
  const data = $derived(usage(app, metric, now));

  /** Pages that come with modules, such as phpMyAdmin and a mail inbox. */
  const tools = $derived([
    ...app.sites.filter((s) => s.module).map((s) => ({ url: s.url, label: modules.find((m) => m.id === s.module)?.name ?? s.domain })),
    ...modules
      .filter((m) => m.enabled)
      .flatMap((m) => (m.web ?? []).filter((w) => !w.problem).map((w) => ({ url: w.url, label: w.label ?? m.name }))),
  ]);

  const ports = $derived(portsInUse(app, proxy));

  // The time axis moves on even when nothing runs and no samples arrive.
  $effect(() => {
    const id = setInterval(() => (now = Date.now()), 10_000);
    return () => clearInterval(id);
  });

  async function read<T>(method: string): Promise<T | null> {
    try {
      return await (await daemon()).call<T>(method);
    } catch {
      // Settings shows these with their errors; here the hint is just left out.
      return null;
    }
  }

  // Which names and pages exist changes with the sites and what runs.
  const setup = $derived(app.connected ? app.sites.map((s) => s.domain).join() : null);
  const live = $derived(app.connected ? services.map((s) => `${s.name}:${s.status}`).join() : null);
  $effect(() => {
    if (setup === null) return;
    void read<HostsStatus>("hosts.status").then((r) => (hosts = r));
    void read<TlsStatus>("tls.status").then((r) => (tls = r));
  });
  $effect(() => {
    if (live === null) return;
    const readProxy = () => void read<ProxyStatus>("proxy.status").then((r) => (proxy = r));
    readProxy();
    // The proxy follows the services a moment later and sends no event.
    const again = setTimeout(readProxy, 3000);
    void read<{ modules: ModuleInfo[] }>("modules.list").then((r) => (modules = r?.modules ?? []));
    return () => clearTimeout(again);
  });

  const askNewest = () => void read<NewestResult>("app.newest").then((r) => (newest = r ?? newest));
  $effect(() => {
    if (app.connected) askNewest();
  });

  async function fix(id: string, f: Fix) {
    fixing = id;
    try {
      if (f.kind === "start") {
        await serviceAction("start", f.service);
        return;
      }
      const r = await (await daemon()).call<{ warnings?: string[] }>(f.method);
      if (f.method === "tls.trust") tls = r as TlsStatus;
      else hosts = r as HostsStatus;
      for (const w of r.warnings ?? []) toast("error", w);
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      fixing = null;
    }
  }
</script>

<!-- The page may stay open for weeks; the daemon looks once a day at most. -->
<svelte:window onfocus={askNewest} />

<div class="page @container">
  <header class="mb-5">
    <h1 class="text-[34px] leading-tight font-medium tracking-[-0.025em]">
      {#if totals.running}
        {totals.running} service{totals.running === 1 ? "" : "s"} running
      {:else if services.length}
        Everything is stopped
      {:else}
        Nothing is set up yet
      {/if}
    </h1>
    <p class="mt-1.5 text-soft">
      {#if issues.length}
        {issues.length === 1 ? "One thing needs" : `${issues.length} things need`} your attention.
      {:else if totals.running}
        All good.
      {:else if services.length}
        Turn on a service below, or start them all.
      {:else}
        Turn on PHP, a web server or a database in <a class="link" href={href("modules")}>Modules</a>.
      {/if}
    </p>
  </header>

  {#if tools.length}
    <div class="mb-5 flex flex-wrap gap-2" role="group" aria-label="Open">
      {#each tools as t (t.url)}
        <a class="btn border-line bg-panel text-soft hover:text-fg" href={t.url} target="_blank" rel="noreferrer">
          <ExternalLink class="size-4" strokeWidth={1.75} />
          {t.label}
        </a>
      {/each}
    </div>
  {/if}

  <section class="card mb-4 px-6 pt-5 pb-4" aria-label="Memory and CPU">
    <div class="flex flex-wrap items-start gap-x-12 gap-y-3">
      <div>
        <p class="mb-1 text-sm text-muted">Memory</p>
        <p class="text-[48px] leading-none font-medium tracking-[-0.04em] tabular-nums">
          {memoryNow[0]}<span class="ml-1.5 text-xl font-normal tracking-normal text-muted">{memoryNow[1]}</span>
        </p>
      </div>
      <div>
        <p class="mb-1 text-sm text-muted">CPU</p>
        <p class="text-[48px] leading-none font-medium tracking-[-0.04em] tabular-nums">
          {totals.cpu.toFixed(1)}<span class="ml-1.5 text-xl font-normal tracking-normal text-muted">%</span>
        </p>
      </div>
      <div class="ml-auto">
        <Segmented
          label="Chart shows"
          options={[
            { id: "memory", label: "Memory" },
            { id: "cpu", label: "CPU" },
          ]}
          value={metric}
          onchange={(m) => (metric = m)}
        />
      </div>
    </div>
    <div class="mt-5"><UsageChart {data} {metric} /></div>
    <ul class="mt-3 flex min-h-5 flex-wrap gap-x-5 gap-y-1 text-sm text-soft">
      {#each data.series as s (s.kind)}
        <li class="flex items-center gap-2">
          <span class="size-2.5 rounded-[3px]" style:background={kindColor(s.kind)}></span>{KIND_LABEL[s.kind]}
        </li>
      {:else}
        <li class="text-muted">Start a service to see what it uses.</li>
      {/each}
    </ul>
  </section>

  <div class="grid grid-cols-1 items-start gap-4 @3xl:grid-cols-[minmax(0,1.62fr)_minmax(0,1fr)]">
    <section class="card order-2 @3xl:order-1" aria-labelledby="o-services">
      <header class="flex items-center justify-between px-5 pt-4 pb-3">
        <h2 id="o-services" class="text-base font-medium">Services</h2>
        <a class="quiet-link" href={href("modules")}>Add a service</a>
      </header>
      <ul>
        {#each services as s (s.name)}
          {@const use = s.status === "running" ? latest(app, s.name) : undefined}
          <li class="flex min-h-[62px] items-center gap-4 border-t border-line px-5">
            <a href={href("services", s.name)} class="flex min-w-0 flex-1 items-center gap-3.5 rounded-lg py-2">
              <ServiceTile name={s.name} lit={s.status === "running"} />
              <span class="min-w-0">
                <span class="block truncate font-medium">
                  {serviceLabel(s.name)}
                  {#if s.version}<span class="ml-1 text-[13px] font-normal text-muted">{s.version}</span>{/if}
                </span>
                <span class="block truncate text-[13px] text-muted">{stateText(app, s)}</span>
              </span>
            </a>
            <span class="hidden @xl:block">
              <Sparkline values={use ? recentMemory(app, s.name) : []} color={kindColor(kindOf(s.name))} />
            </span>
            <span class="w-16 text-right tabular-nums">{use ? memory(use.memory_bytes) : ""}</span>
            <ServiceSwitch service={s} />
          </li>
        {:else}
          <li class="border-t border-line px-5 py-7 text-sm text-muted">No modules are on yet.</li>
        {/each}
      </ul>
    </section>

    <div class="order-1 grid gap-4 @3xl:order-2">
      {#each issues as p (p.id)}
        <section class="rounded-[14px] border border-(--alert-line) bg-(--alert) px-5 py-4" aria-label={p.title}>
          <h2 class="flex items-center gap-2.5 text-base font-medium text-(--alert-title)">
            <TriangleAlert class="size-[18px] shrink-0" strokeWidth={1.75} />
            {p.title}
          </h2>
          <p class="selectable mt-1.5 line-clamp-6 text-sm break-words text-(--alert-text)">{p.text}</p>
          <div class="mt-3.5 flex flex-wrap items-center gap-2">
            {#if p.fix}
              {@const f = p.fix}
              <button
                class="btn h-8 border-(--alert-title) bg-(--alert-title) text-(--alert) hover:bg-(--alert-title) hover:opacity-90"
                disabled={fixing !== null}
                onclick={() => fix(p.id, f)}
              >
                {#if fixing === p.id}<LoaderCircle class="size-4 animate-spin" />{/if}
                {f.label}
              </button>
            {/if}
            {#if p.more}
              <a class="btn h-8 border-(--alert-line) bg-transparent text-(--alert-title) hover:bg-(--alert-line)" href={p.more.href}>{p.more.label}</a>
            {/if}
          </div>
        </section>
      {/each}

      <!-- With another version of the service running, the update is half done. -->
      {#if newest?.newer && newest.release && !app.otherVersion}
        <section class="card flex items-center gap-4 px-5 py-4" aria-labelledby="o-newer">
          <div class="min-w-0 flex-1">
            <h2 id="o-newer" class="text-base font-medium">Javal Env {newest.release.version} is out</h2>
            <p class="text-[13px] text-muted" role="status">
              {#if app.updating}
                Downloading. The app then closes, and opens again when it is installed.
              {:else}
                You have {newest.current}.{#if newest.can_install}&nbsp;Updating stops what runs for about a minute and starts it again.{/if}
              {/if}
            </p>
          </div>
          {#if newest.can_install}
            <button class="btn btn-primary shrink-0" disabled={app.updating} onclick={installUpdate}>
              {#if app.updating}
                <LoaderCircle class="size-4 animate-spin" />
              {:else}
                <Download class="size-4" strokeWidth={1.75} />
              {/if}
              {app.updating ? "Updating" : "Update now"}
            </button>
          {:else}
            <a class="btn border-line bg-panel text-soft hover:text-fg" href={newest.release.url} target="_blank" rel="noreferrer">
              <ExternalLink class="size-4" strokeWidth={1.75} />
              Get it
            </a>
          {/if}
        </section>
      {/if}

      <section class="card" aria-labelledby="o-sites">
        <header class="flex items-center justify-between px-5 pt-4 pb-3">
          <h2 id="o-sites" class="text-base font-medium">Sites</h2>
          {#if sites.length}<a class="quiet-link" href={href("sites")}>See all</a>{/if}
        </header>
        <ul>
          {#each sites.slice(0, SITES) as site (site.name)}
            {@const state = siteState(app, site)}
            <li class="flex min-h-[58px] items-center gap-3 border-t border-line pr-3 pl-5">
              <StateDot tone={state.tone} />
              <a class="min-w-0 flex-1 rounded-lg py-2" href={href("sites", site.name)}>
                <span class="block truncate font-medium">{site.domain}</span>
                <span class="block truncate text-[13px] text-muted">{state.text}</span>
              </a>
              <a class="btn-icon size-9" href={site.url} target="_blank" rel="noreferrer" title="Open in the browser" aria-label="Open {site.domain} in the browser">
                <ExternalLink class="size-[18px]" strokeWidth={1.75} />
              </a>
            </li>
          {:else}
            <li class="border-t border-line px-5 py-5 text-sm text-muted">
              Give a project folder its own .test address. <a class="link" href={href("sites", NEW)}>Add your first site</a>
            </li>
          {/each}
        </ul>
      </section>

      {#if ports.length}
        <section class="card px-5 pt-4 pb-5" aria-labelledby="o-ports">
          <h2 id="o-ports" class="mb-3 text-base font-medium">Ports in use</h2>
          <ul class="flex flex-wrap gap-2">
            {#each ports as p (`${p.port} ${p.name}`)}
              <li>
                <a class="flex items-baseline gap-2 rounded-lg bg-panel-2 px-2.5 py-1 text-[13px] text-soft hover:bg-lift" href={p.service ? href("services", p.service) : href("sites")}>
                  <span class="font-mono font-medium text-fg">{p.port}</span>{p.name}
                </a>
              </li>
            {/each}
          </ul>
        </section>
      {/if}
    </div>
  </div>
</div>
