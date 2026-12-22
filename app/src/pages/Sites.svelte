<script lang="ts">
  import { Globe, Plus } from "@lucide/svelte";
  import NewSite from "../lib/components/NewSite.svelte";
  import SiteDetail from "../lib/components/SiteDetail.svelte";
  import StateDot from "../lib/components/StateDot.svelte";
  import { daemon } from "../lib/daemon";
  import { href, NEW, type Route } from "../lib/route";
  import { ownSites, siteState } from "../lib/services";
  import { minors } from "../lib/sites";
  import { app } from "../lib/state.svelte";
  import type { DesktopTool, InstalledVersion } from "../lib/types";

  let { route }: { route: Route } = $props();

  /** The user's sites, then the ones modules bring. */
  const sites = $derived([...ownSites(app), ...app.sites.filter((s) => s.module)]);
  const open = $derived(sites.find((s) => s.name === route.detail) ?? sites[0]);
  let php = $state<string[]>([]);
  let tools = $state<DesktopTool[]>([]);

  void daemon()
    .then((d) => d.desktopTools())
    .then((t) => (tools = t))
    // The page works without the buttons.
    .catch(() => {});

  $effect(() => {
    if (!app.connected) return;
    void daemon()
      .then((d) => d.call<{ versions: InstalledVersion[] }>("versions.installed", { tool: "php" }))
      .then((r) => (php = minors(r.versions.map((v) => v.version))))
      // A site's own version is still shown; there is just nothing to pick.
      .catch(() => (php = []));
  });

  function closed(added: string | null) {
    // Stay where the user went meanwhile.
    if (route.page === "sites" && route.detail === NEW) location.hash = href("sites", added ?? undefined);
  }
</script>

<div class="page">
  {#if open}
    <div class="grid grid-cols-[190px_minmax(0,1fr)] items-start gap-6 lg:grid-cols-[270px_minmax(0,1fr)] lg:gap-8">
      <nav aria-label="Sites" class="flex flex-col gap-0.5">
        {#each sites as s (s.name)}
          {@const state = siteState(app, s)}
          <a
            href={href("sites", s.name)}
            aria-current={s === open ? "page" : undefined}
            class="flex min-h-14 items-center gap-3 rounded-[10px] px-3 py-2 {s === open ? 'bg-accent-soft' : 'hover:bg-panel'}"
          >
            <StateDot tone={state.tone} />
            <span class="min-w-0">
              <span class="block truncate font-medium">{s.domain}</span>
              <span class="block truncate text-[13px] text-muted">{state.text}</span>
            </span>
          </a>
        {/each}
      </nav>
      {#key open.name}<SiteDetail site={open} {php} {tools} />{/key}
    </div>
  {:else}
    <div class="mx-auto flex max-w-md flex-col items-center pt-24 text-center">
      <Globe class="size-9 text-muted" strokeWidth={1.25} />
      <h1 class="title mt-4">No sites yet</h1>
      <p class="mt-2 text-soft">Choose a project folder, and it opens in your browser at its own .test address.</p>
      <a class="btn btn-primary mt-5" href={href("sites", NEW)}><Plus class="size-4" /> New site</a>
    </div>
  {/if}
</div>

{#if route.detail === NEW}<NewSite {php} onclose={closed} />{/if}
