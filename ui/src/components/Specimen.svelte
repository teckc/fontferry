<script context="module" lang="ts">
  import index from "../specimens/specimens.tsv?raw";
  const sources = import.meta.glob<string>("../specimens/*.png", {
    query: "?url&no-inline", import: "default", eager: true,
  });
  const samples = new Map(index.trim().split(/\r?\n/).map(row => {
    const [id, version, family, text] = row.split("\t");
    return [id, { version, family, text, src: sources["../specimens/" + id + ".png"] }];
  }));
</script>

<script lang="ts">
  export let id: string;
  export let detail = false;
  $: sample = samples.get(id);
</script>

{#if sample}
  <span class="specimen" class:detail>
    <img src={sample.src} alt={"字样：" + sample.text} />
    {#if detail}<small>字样 · {sample.family} · {sample.version} · 默认包</small>{/if}
  </span>
{/if}

<style>
  .specimen { display: block; min-width: 0; }
  img { display: block; width: 100%; max-width: 175px; height: 44px; object-fit: contain; object-position: left center; filter: var(--ink-filter, none); }
  .detail img { max-width: 330px; height: 82px; }
  small { font-size: 12px; color: var(--muted); }
  .detail { margin-bottom: 18px; }
</style>
