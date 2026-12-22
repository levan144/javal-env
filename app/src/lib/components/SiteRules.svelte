<script lang="ts">
  import { Plus } from "@lucide/svelte";
  import { daemon } from "../daemon";
  import { serviceLabel } from "../format";
  import { drafts, examples, tokens, withExample } from "../rules";
  import { app, errorText, refreshSites, toast } from "../state.svelte";
  import type { SiteConfig, SiteInfo } from "../types";
  import Segmented from "./Segmented.svelte";

  /** The web server config of one site: the user's own rules, checked by the
   *  server when saved, and the whole file to read. Made anew per server. */
  let { site }: { site: SiteInfo } = $props();

  // svelte-ignore state_referenced_locally
  const { name, server } = site;
  const key = `${name} ${server}`;

  let config = $state<SiteConfig | null>(null);
  let text = $state("");
  let view = $state<"rules" | "file">("rules");
  let refused = $state("");
  let failed = $state("");
  let busy = $state(false);

  const changed = $derived(!!config && text !== config.rules);
  const running = $derived(app.services.some((s) => s.name === server && s.status === "running"));
  const shown = $derived(view === "rules" ? text : (config?.file ?? ""));
  const lines = $derived(shown.split("\n").length);

  $effect(() => {
    if (!app.connected || config) return;
    void daemon()
      .then((d) => d.call<SiteConfig>("sites.config", { name }))
      .then((c) => {
        failed = "";
        const draft = drafts.get(key);
        text = draft?.text ?? c.rules;
        if (draft && draft.was !== c.rules) refused = ELSEWHERE;
        config = c;
      })
      .catch((e) => (failed = errorText(e)));
  });

  $effect(() => {
    if (!config) return;
    if (changed) drafts.set(key, { text, was: config.rules });
    else drafts.delete(key);
  });

  async function save() {
    if (busy || !config || !changed) return;
    busy = true;
    const sent = text;
    const was = config.rules;
    const d = await daemon();
    try {
      const c = await d.call<SiteConfig>("sites.set_config", { name, rules: sent, server, was });
      refused = "";
      config = c;
      // Keep what was typed meanwhile.
      if (text === sent) text = c.rules;
      toast("ok", running ? `${serviceLabel(server)} uses your rules` : "Rules saved");
      for (const w of c.warnings ?? []) toast("error", w);
      await refreshSites().catch(() => {});
    } catch (e) {
      refused = errorText(e);
      // Changed in another program: the next save starts from what is there.
      const now = await d.call<SiteConfig>("sites.config", { name }).catch(() => null);
      if (now?.server === server && now.rules !== was) {
        refused = ELSEWHERE;
        config = now;
      }
    } finally {
      busy = false;
    }
  }

  const ELSEWHERE = "These rules were changed elsewhere since you started editing. Undo shows what is saved now, saving replaces it.";
  const colour = { comment: "text-muted", string: "text-ok", name: "text-nap" };
</script>

<section class="card overflow-hidden" aria-label="{serviceLabel(server)} config of {site.domain}">
  <div class="flex flex-col gap-3 border-b border-line px-5 py-4">
    <div class="flex flex-wrap items-center gap-3">
      <h2 class="flex-1 font-medium">{view === "rules" ? "Your rules" : "Full file"}</h2>
      <Segmented
        label="Show"
        options={[
          { id: "rules", label: "Your rules" },
          { id: "file", label: "Full file" },
        ]}
        value={view}
        onchange={(v) => (view = v)}
      />
    </div>
    {#if view === "rules"}
      <div class="flex flex-wrap gap-2" role="group" aria-label="Add an example">
        {#each examples(server) as e (e.label)}
          <button class="btn h-8 border-transparent px-2.5 text-soft" disabled={!config} onclick={() => (text = withExample(text, e))}><Plus class="size-3.5" /> {e.label}</button>
        {/each}
      </div>
    {:else}
      <p class="text-sm text-muted">Javal Env writes this file and includes your rules in it. It cannot be changed here.</p>
    {/if}
  </div>

  {#if failed}
    <p class="selectable px-5 py-4 text-sm text-err">{failed}</p>
  {:else if view === "file" && config && !config.file}
    <p class="px-5 py-4 text-sm text-muted">Nothing here until {serviceLabel(server)} starts for the first time.</p>
  {:else}
    <div class="max-h-[60vh] min-h-52 overflow-auto bg-bg py-3 font-mono text-[13px] leading-6">
      <div class="flex min-w-max">
        <div class="sticky left-0 z-10 shrink-0 bg-bg pr-4 pl-5 text-right text-muted" aria-hidden="true">
          {#each { length: lines } as _, i (i)}<div>{i + 1}</div>{/each}
        </div>
        <!-- The coloured text sits under a transparent field of the same size. -->
        <div class="relative min-h-46 flex-1 pr-5">
          <pre class={view === "file" ? "selectable" : ""} aria-hidden={view === "rules"}>{#each tokens(shown) as t, i (i)}<span class={t.kind ? colour[t.kind] : ""}>{t.text}</span>{/each}{"\n"}</pre>
          {#if view === "rules"}
            <textarea
              class="absolute inset-0 size-full resize-none overflow-hidden bg-transparent whitespace-pre text-transparent caret-fg outline-none"
              bind:value={text}
              disabled={!config}
              spellcheck="false"
              autocapitalize="off"
              autocomplete="off"
              wrap="off"
              aria-label="Your rules"
              onkeydown={(e) => {
                if ((e.ctrlKey || e.metaKey) && e.key === "s") {
                  e.preventDefault();
                  void save();
                }
              }}
            ></textarea>
          {/if}
        </div>
      </div>
    </div>
  {/if}

  {#if view === "rules" && config}
    {#if refused}
      <p class="selectable border-t border-(--alert-line) bg-(--alert) px-5 py-3 font-mono text-[13px] break-words whitespace-pre-wrap text-(--alert-text)" role="alert">{refused}</p>
    {/if}
    <div class="flex flex-wrap items-center gap-x-4 gap-y-2 border-t border-line px-5 py-3">
      <p class="min-w-0 flex-1 text-sm text-muted">
        {#if changed}
          Not saved yet. {serviceLabel(server)} checks your rules first, and keeps the old ones if it refuses them.
        {:else if config.rules}
          Saved in <span class="selectable font-mono text-[13px] break-all">{config.path}</span>
        {:else}
          No rules of your own yet.
        {/if}
      </p>
      {#if changed}<button class="btn" disabled={busy} onclick={() => ((text = config?.rules ?? ""), (refused = ""))}>Undo</button>{/if}
      <button class="btn btn-primary" disabled={busy || !changed} onclick={save}>{running ? "Save and reload" : "Save"}</button>
    </div>
  {/if}
</section>
