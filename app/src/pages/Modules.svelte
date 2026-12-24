<script lang="ts">
  import { Download, LoaderCircle, Trash2, TriangleAlert } from "@lucide/svelte";
  import Switch from "../lib/components/Switch.svelte";
  import { confirmed, daemon } from "../lib/daemon";
  import { errorText, refreshServices, refreshSites, toast } from "../lib/state.svelte";
  import type { AvailableResult, InstallResult, ModuleInfo } from "../lib/types";

  const CATEGORIES: [string, string][] = [
    ["web-server", "Web servers"],
    ["language", "Languages"],
    ["database", "Databases"],
    ["web-app", "Web apps"],
    ["tool", "Tools"],
    ["cache", "Caches"],
    ["mail", "Mail"],
    ["search", "Search"],
    ["storage", "Storage"],
    ["queue", "Queues"],
  ];

  let modules = $state<ModuleInfo[]>([]);
  let loadError = $state<string | null>(null);
  /** Versions the registry offers, by tool; `null` until loaded. */
  let available = $state<Record<string, string[]> | null>(null);
  let registryError = $state<string | null>(null);
  /** Tool being installed or changed; one action per module at a time. */
  let busy = $state<Record<string, string>>({});
  /** Version picked in each module's install menu; "" = the newest offered. */
  let pick = $state<Record<string, string>>({});

  const groups = $derived(
    CATEGORIES.map(([id, label]) => ({
      id,
      label,
      items: modules.filter((m) => m.category === id),
    }))
      .concat([
        {
          id: "other",
          label: "Other",
          items: modules.filter((m) => !CATEGORIES.some(([id]) => id === m.category)),
        },
      ])
      .filter((g) => g.items.length > 0),
  );

  async function load() {
    const d = await daemon();
    try {
      const r = await d.call<{ modules: ModuleInfo[] }>("modules.list");
      modules = r.modules;
      loadError = null;
    } catch (e) {
      loadError = errorText(e);
    }
  }

  async function loadAvailable() {
    const d = await daemon();
    try {
      const r = await d.call<AvailableResult>("versions.available", {});
      available = Object.fromEntries(r.tools.map((t) => [t.tool, t.versions]));
      registryError = null;
    } catch (e) {
      available = {};
      registryError = errorText(e);
    }
  }

  $effect(() => {
    void load();
    void loadAvailable();
  });

  /** Everything a module change can touch. */
  async function afterChange() {
    await Promise.all([load(), refreshServices().catch(() => {}), refreshSites().catch(() => {})]);
  }

  async function run(m: ModuleInfo, what: string, job: () => Promise<string>) {
    busy[m.tool] = what;
    try {
      toast("ok", await job());
    } catch (e) {
      toast("error", errorText(e));
    } finally {
      // Also after a failure: the list then shows what really happened.
      await afterChange();
      delete busy[m.tool];
    }
  }

  function toggle(m: ModuleInfo) {
    const on = !m.enabled;
    void run(m, on ? "Turning on" : "Turning off", async () => {
      const d = await daemon();
      await d.call(on ? "modules.enable" : "modules.disable", { module: m.id });
      return `${m.name} is ${on ? "on" : "off"}`;
    });
  }

  function install(m: ModuleInfo) {
    const choices = offered(m);
    const picked = pick[m.tool];
    const version = picked && choices.includes(picked) ? picked : choices[0];
    // The installed version leaves the menu; start from the newest again.
    pick[m.tool] = "";
    void run(m, "Installing", async () => {
      const d = await daemon();
      const r = await d.call<InstallResult>("versions.install", { tool: m.tool, version });
      const done = r.downloaded ? "installed" : "was already installed";
      return `${m.name} ${r.version} ${done}${r.turned_on ? " and turned on" : ""}`;
    });
  }

  async function remove(m: ModuleInfo, version: string) {
    if (!(await confirmed(`Remove ${m.name} ${version}? Its files are deleted; your data and sites stay.`))) return;
    void run(m, `Removing ${version}`, async () => {
      const d = await daemon();
      await d.call("versions.remove", { tool: m.tool, version });
      return `${m.name} ${version} removed`;
    });
  }

  /** Registry versions not installed yet. */
  function offered(m: ModuleInfo): string[] {
    return (available?.[m.tool] ?? []).filter((v) => !m.installed.includes(v));
  }
</script>

<div class="page flex flex-col gap-5">
  <header>
    <h1 class="title">Modules</h1>
    <p class="mt-1.5 text-soft">
      Install what you use, in the versions you need. Turn off what you don't: it then takes no memory
      and leaves the sidebar alone.
    </p>
  </header>

  {#if loadError}
    <p class="selectable text-sm text-err" role="alert">{loadError}</p>
  {/if}
  {#if registryError}
    <div class="flex items-start gap-2 rounded-lg border border-line bg-panel px-3 py-2 text-sm text-warn">
      <TriangleAlert class="mt-0.5 size-4 shrink-0" />
      <span class="selectable">The version registry is not reachable, so only installed versions are shown. {registryError}</span>
    </div>
  {/if}

  {#each groups as group (group.id)}
    <section class="flex flex-col gap-2">
      <h2 class="text-base font-medium">{group.label}</h2>
      <ul class="card divide-y divide-line">
        {#each group.items as m (m.id)}
          {@const choices = offered(m)}
          <li class="flex flex-col gap-3 px-4 py-3 md:flex-row md:items-center">
            <div class="min-w-0 flex-1">
              <div class="flex items-center gap-2 text-sm">
                <span class="font-semibold">{m.name}</span>
                {#if busy[m.tool]}
                  <span class="flex items-center gap-1 text-[13px] text-muted">
                    <LoaderCircle class="size-3.5 animate-spin" /> {busy[m.tool]}…
                  </span>
                {/if}
              </div>
              <p class="mt-0.5 text-[13px] text-muted">{m.description}</p>
              {#if m.enabled}
                {#each m.web ?? [] as w (w.domain)}
                  <p class="mt-1 text-[13px]">
                    {#if w.problem}
                      <span class="text-warn">Web page on 127.0.0.1:{w.port}; no name: {w.problem}</span>
                    {:else}
                      <a href={w.url} target="_blank" rel="noreferrer" class="link">{w.label ?? w.domain}</a>
                      <span class="text-muted">while {w.service} runs</span>
                    {/if}
                  </p>
                {/each}
              {/if}
              {#if m.installed.length > 0}
                <div class="mt-2 flex flex-wrap gap-1.5">
                  {#each m.installed as v (v)}
                    <span class="flex items-center gap-1 rounded bg-panel-2 py-0.5 pr-0.5 pl-2 text-[13px]">
                      {v}
                      <button
                        class="rounded p-0.5 text-muted hover:text-err disabled:opacity-40"
                        disabled={!!busy[m.tool]}
                        aria-label="Remove {m.name} {v}"
                        title="Remove {v}"
                        onclick={() => remove(m, v)}
                      >
                        <Trash2 class="size-3" />
                      </button>
                    </span>
                  {/each}
                </div>
              {:else}
                <p class="mt-1 text-[13px] text-muted">No version installed.</p>
              {/if}
            </div>

            <div class="flex shrink-0 items-center gap-2">
              {#if available === null}
                <span class="text-[13px] text-muted">Loading versions…</span>
              {:else if choices.length > 0}
                <select
                  class="field w-28"
                  bind:value={pick[m.tool]}
                  aria-label="Version of {m.name} to install"
                  disabled={!!busy[m.tool]}
                >
                  {#each choices as v, i (v)}<option value={i === 0 ? "" : v}>{v}</option>{/each}
                </select>
                <button class="btn" disabled={!!busy[m.tool]} onclick={() => install(m)}>
                  <Download class="size-4" /> Install
                </button>
              {/if}
              <Switch checked={m.enabled} disabled={!!busy[m.tool]} label="{m.name} on" onchange={() => toggle(m)} />
            </div>
          </li>
        {/each}
      </ul>
    </section>
  {/each}
</div>
