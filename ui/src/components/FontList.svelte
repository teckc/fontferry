<script lang="ts">
  import type { Dashboard, FontDefinition } from "../types";

  export let data: Dashboard;
  export let open: (font: FontDefinition, version: string, variants: string[]) => void;
  let input = "";

  // Resolve against the receiving catalog. A list cannot define sources or grant updates.
  function resolve(text: string, catalog: FontDefinition[]) {
    const seen = new Set<string>();
    return text.trim().split(/\r?\n/).filter(line => line.trim()).map(line => {
      const [id, version, packages, ...extra] = line.trim().split(/\s+/);
      const font = catalog.find(f => f.id === id);
      const variants = packages?.split(",") ?? [];
      const valid = font && !seen.has(id) && !extra.length && version && variants.length
        && new Set(variants).size === variants.length
        && variants.every(key => font.variants.some(v => !v.webOnly && v.id === key));
      seen.add(id);
      return { id, font: valid ? font : undefined, version, variants };
    });
  }

  $: catalog = data.fonts.filter(f => f.deliveryPolicy === "autoInstall"
    && !data.userSourceIds?.includes(f.id));
  $: items = data.installed.filter(i => i.variantIds?.length && catalog.some(f => f.id === i.fontId));
  $: output = items.map(i => [i.fontId, i.version, i.variantIds.join(",")].join(" ")).join("\n");
  $: rows = resolve(input, catalog);
</script>

<details class="transfer">
  <summary>换电脑 · 字体清单</summary>
  <p>只传递目录字体的版本和字体包，不含文件、路径、自定义来源或自动安装授权。</p>
  {#if output}
    <label>本机清单 · 选中后复制
      <textarea readonly rows="3" value={output} onfocus={event => event.currentTarget.select()}></textarea>
    </label>
  {/if}
  {#if data.installed.length > items.length}
    <p>另有 {data.installed.length - items.length} 项缺少目录或字体包信息，未导出。</p>
  {/if}
  <label>粘贴另一台电脑的清单，逐项核对后安装
    <textarea rows="3" maxlength="16384" spellcheck="false" placeholder="fira-code 6.2 standard" bind:value={input}></textarea>
  </label>
  {#each rows as { id, font, version, variants }}
    {#if font}
      {@const current = items.find(i => i.fontId === id)}
      {@const matches = current?.version === version && current.variantIds.length === variants.length && variants.every(v => current.variantIds.includes(v))}
      <button class="font-row" disabled={matches} onclick={() => open(font!, version, variants)}>
        <strong>{font.name} · {version}</strong><span class="grow">{variants.join("、")}</span>
        <span>{matches ? "已一致" : current ? "对比本机 " + current.version : "查看字体"}</span>
      </button>
    {:else}
      <p role="alert">{id}：重复、格式错误或本机目录不支持此选择。</p>
    {/if}
  {/each}
</details>

<style>
  .transfer { margin-top: 24px; color: var(--muted); font-size: 14px; overflow-wrap: anywhere; }
  summary { cursor: pointer; padding: 10px 0; font-weight: 700; color: var(--text); }
  textarea { display: block; width: 100%; margin: 8px 0 16px; padding: 10px; resize: vertical;
    color: var(--text); background: var(--surface); border: 1px solid var(--border-strong); border-radius: 8px; }
</style>
