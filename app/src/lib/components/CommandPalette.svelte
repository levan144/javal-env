<script lang="ts">
  import { commands, search, type Command } from "../commands";
  import { daemon } from "../daemon";
  import { allServices, app, errorText, serviceAction, toast } from "../state.svelte";

  let { onclose }: { onclose: () => void } = $props();
  let text = $state("");
  let at = $state(0);
  let box: HTMLDialogElement | undefined = $state();
  const found = $derived(search(commands(app), text));
  /** Stays on the list when it gets shorter under the selection. */
  const picked = $derived(Math.min(at, found.length - 1));

  $effect(() => {
    box?.showModal();
  });

  function run(c: Command) {
    box?.close();
    const r = c.run;
    if (r.kind === "go") location.hash = r.href;
    else if (r.kind === "service") void serviceAction(r.action, r.name);
    else if (r.kind === "all") void allServices(r.action);
    else {
      void daemon()
        .then((d) => d.openUrl(r.url))
        .catch((e) => toast("error", errorText(e)));
    }
  }

  function onkeydown(e: KeyboardEvent) {
    // Enter that ends typing in an input method is not a choice.
    if (e.isComposing) return;
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (!found.length) return;
      at = (picked + (e.key === "ArrowDown" ? 1 : found.length - 1)) % found.length;
      document.getElementById(`cmd-${at}`)?.scrollIntoView({ block: "nearest" });
    } else if (e.key === "Enter") {
      e.preventDefault();
      const c = found[picked];
      if (c) run(c);
    }
  }
</script>

<dialog
  bind:this={box}
  {onclose}
  onclick={(e) => {
    // Only a click beside the dialog's content lands on the dialog itself.
    if (e.target === box) box?.close();
  }}
  aria-label="Search or run a command"
  class="mx-auto mt-[12vh] w-[min(560px,calc(100vw-32px))] overflow-hidden rounded-2xl border border-line-2 bg-panel p-0 text-fg shadow-2xl backdrop:bg-black/60"
>
  <input
    class="h-14 w-full border-b border-line bg-transparent px-5 text-base outline-none placeholder:text-muted"
    placeholder="Open shop, restart nginx…"
    bind:value={text}
    oninput={() => (at = 0)}
    {onkeydown}
    role="combobox"
    aria-label="Search"
    aria-expanded="true"
    aria-controls="cmd-list"
    aria-activedescendant={found.length ? `cmd-${picked}` : undefined}
    autocomplete="off"
    spellcheck="false"
  />
  <div id="cmd-list" role="listbox" aria-label="Commands" class="max-h-[52vh] overflow-y-auto p-2">
    {#each found as c, i (c.id)}
      <button
        id="cmd-{i}"
        role="option"
        tabindex="-1"
        aria-selected={i === picked}
        class="flex h-11 w-full items-center gap-3 rounded-[9px] px-3 text-left text-[15px] {i === picked ? 'bg-panel-2' : ''}"
        onpointermove={() => (at = i)}
        onclick={() => run(c)}
      >
        <span class="truncate">{c.label}</span>
        <span class="ml-auto shrink-0 text-[13px] text-muted">{c.hint}</span>
      </button>
    {:else}
      <p class="px-3 py-4 text-sm text-muted">Nothing matches. Try a service, a site or a page.</p>
    {/each}
  </div>
</dialog>
