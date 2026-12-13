<script lang="ts">
  import { TriangleAlert } from "@lucide/svelte";
  import Sidebar from "./lib/components/Sidebar.svelte";
  import Toasts from "./lib/components/Toasts.svelte";
  import { app, start } from "./lib/state.svelte";
  import Dashboard from "./pages/Dashboard.svelte";
  import Services from "./pages/Services.svelte";
  import Sites from "./pages/Sites.svelte";

  const pages = { dashboard: Dashboard, services: Services, sites: Sites } as const;
  type Page = keyof typeof pages;

  function fromHash(): Page {
    const id = location.hash.replace(/^#\/?/, "");
    return id in pages ? (id as Page) : "dashboard";
  }

  let page = $state<Page>(fromHash());
  const Current = $derived(pages[page]);

  $effect(() => {
    const onhash = () => (page = fromHash());
    window.addEventListener("hashchange", onhash);
    void start();
    return () => window.removeEventListener("hashchange", onhash);
  });
</script>

<div class="flex h-full">
  <Sidebar {page} />
  <main class="flex min-w-0 flex-1 flex-col overflow-auto">
    {#if app.error}
      <div class="flex items-center gap-2 border-b border-line bg-panel px-6 py-2 text-[13px] text-err" role="alert">
        <TriangleAlert class="size-4 shrink-0" />
        <span class="selectable">{app.error}</span>
      </div>
    {/if}
    <Current />
  </main>
</div>
<Toasts />
