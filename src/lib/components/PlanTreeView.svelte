<script lang="ts">
  import { SvelteSet } from "svelte/reactivity";
  import { foldableIds, type PlanNode, type PlanTree } from "$lib/planTree";

  interface Props {
    tree: PlanTree;
  }

  let { tree }: Props = $props();

  // Ids of collapsed nodes. Everything starts expanded: a plan is read top to bottom, and the
  // marks (heaviest / estimate off) must be visible without opening anything. The parent
  // re-creates this component per result ({#key}), so a new plan starts expanded again.
  const collapsed = new SvelteSet<string>();

  const toggle = (id: string) => {
    if (collapsed.has(id)) {
      collapsed.delete(id);
    } else {
      collapsed.add(id);
    }
  };

  const collapseAll = () => {
    for (const id of foldableIds(tree)) {
      collapsed.add(id);
    }
  };
</script>

{#snippet planNode(node: PlanNode)}
  <li data-annotate="plan-node-{node.id}">
    <div
      class="flex items-start gap-1 rounded px-1 py-0.5 hover:bg-zinc-800/60 {node.heaviest
        ? 'bg-red-500/10'
        : ''}"
    >
      {#if node.children.length > 0}
        <button
          class="mt-px w-4 shrink-0 text-zinc-500 hover:text-zinc-200"
          aria-label={collapsed.has(node.id) ? "Expand" : "Collapse"}
          aria-expanded={!collapsed.has(node.id)}
          data-annotate="button-plan-toggle-{node.id}"
          onclick={() => toggle(node.id)}
        >
          <i
            class="bi {collapsed.has(node.id) ? 'bi-caret-right-fill' : 'bi-caret-down-fill'}"
            aria-hidden="true"
          ></i>
        </button>
      {:else}
        <span class="w-4 shrink-0"></span>
      {/if}
      <div class="min-w-0">
        <div class="flex flex-wrap items-center gap-1.5">
          <span class="font-semibold text-zinc-100">{node.title}</span>
          {#if node.heaviest}
            <span
              class="rounded border border-red-500/50 bg-red-500/15 px-1 text-[10px] text-red-300"
              title={tree.engine === "postgres"
                ? "Largest self time in this plan"
                : "Largest own cost in this plan (estimated)"}
              data-annotate="plan-mark-heaviest">heaviest</span
            >
          {/if}
          {#if node.misestimated}
            <span
              class="rounded border border-amber-500/50 bg-amber-500/15 px-1 text-[10px] text-amber-300"
              title="Estimated and actual rows differ by 10x or more (stale statistics?)"
              data-annotate="plan-mark-misestimate">estimate off 10x+</span
            >
          {/if}
        </div>
        {#if node.details.length > 0}
          <div class="flex flex-wrap gap-x-3 text-zinc-400">
            {#each node.details as detail (detail.label)}
              <span class="break-all"
                ><span class="text-zinc-500">{detail.label}:</span> {detail.value}</span
              >
            {/each}
          </div>
        {/if}
      </div>
    </div>
    {#if node.children.length > 0 && !collapsed.has(node.id)}
      <ul class="ml-3 border-l border-zinc-700 pl-2">
        {#each node.children as child (child.id)}
          {@render planNode(child)}
        {/each}
      </ul>
    {/if}
  </li>
{/snippet}

<div class="px-3 py-2 font-mono text-xs" data-annotate="plan-tree">
  <div class="mb-1 flex flex-wrap items-center gap-3 text-zinc-400">
    {#each tree.summary as item (item.label)}
      <span><span class="text-zinc-500">{item.label}:</span> {item.value}</span>
    {/each}
    <span class="flex gap-1">
      <button
        class="rounded border border-zinc-700 px-1.5 py-0.5 hover:bg-zinc-700 hover:text-zinc-200"
        data-annotate="button-plan-expand-all"
        onclick={() => collapsed.clear()}>Expand all</button
      >
      <button
        class="rounded border border-zinc-700 px-1.5 py-0.5 hover:bg-zinc-700 hover:text-zinc-200"
        data-annotate="button-plan-collapse-all"
        onclick={collapseAll}>Collapse all</button
      >
    </span>
  </div>
  <ul>
    {@render planNode(tree.root)}
  </ul>
</div>
