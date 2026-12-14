<script lang="ts">
  import { Play, TriangleAlert } from "@lucide/svelte";
  import { daemon } from "./lib/daemon";
  import Sidebar from "./lib/components/Sidebar.svelte";
  import Toasts from "./lib/components/Toasts.svelte";
  import { app, errorText, start, startDaemon, toast } from "./lib/state.svelte";
  import Dashboard from "./pages/Dashboard.svelte";
  import Services from "./pages/Services.svelte";
  import Databases from "./pages/Databases.svelte";
  import Modules from "./pages/Modules.svelte";
  import Plugins from "./pages/Plugins.svelte";
  import Settings from "./pages/Settings.svelte";
  import Sites from "./pages/Sites.svelte";

  const pages = {
    dashboard: Dashboard,
    services: Services,
    sites: Sites,
    databases: Databases,
    modules: Modules,
    plugins: Plugins,
    settings: Settings,
  } as const;
  type Page = keyof typeof pages;

  function fromHash(): Page {
    const id = location.hash.replace(/^#\/?/, "");
    return id in pages ? (id as Page) : "dashboard";
  }

  let page = $state<Page>(fromHash());
  const Current = $derived(pages[page]);

  /** Links to sites open in the default browser, not inside the app. */
  function onclick(e: MouseEvent) {
    const a = (e.target as Element | null)?.closest?.("a[target=_blank]");
    if (!(a instanceof HTMLAnchorElement)) return;
    e.preventDefault();
    void daemon()
      .then((d) => d.openUrl(a.href))
      .catch((err) => toast("error", errorText(err)));
  }

  $effect(() => {
    const onhash = () => (page = fromHash());
    window.addEventListener("hashchange", onhash);
    void start();
    return () => window.removeEventListener("hashchange", onhash);
  });
</script>

<svelte:document {onclick} />

<div class="flex h-full">
  <Sidebar {page} />
  <main class="flex min-w-0 flex-1 flex-col overflow-auto">
    {#if app.error}
      <div class="flex items-center gap-2 border-b border-line bg-panel px-6 py-2 text-[13px] text-err" role="alert">
        <TriangleAlert class="size-4 shrink-0" />
        <span class="selectable min-w-0 flex-1">{app.error}</span>
        {#if !app.connected}
          <button class="btn shrink-0" onclick={startDaemon}><Play class="size-3.5" /> Start service</button>
        {/if}
      </div>
    {/if}
    <!-- While disconnected the figures are stale: dim them and block actions. -->
    <div class="flex min-h-0 flex-1 flex-col {app.connected ? '' : 'opacity-50'}" inert={!app.connected}>
      <!-- Keyed so each visit reloads the page's data. -->
      {#key page}<Current />{/key}
    </div>
  </main>
</div>
<Toasts />
