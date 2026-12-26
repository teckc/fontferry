<script lang="ts">
  import { version } from "../../../package.json";
  export let error: string;
  export let blocked = false;
  export let channel: string;
  export let scheduled: boolean | null | undefined;
  let feedback = "";
  function category(raw: string) {
    if (/另一 FontFerry 进程|正在使用|database is locked/i.test(raw)) return "写入占用";
    if (/receipt|收据/i.test(raw)) return "操作收据不匹配";
    if (/缺少管理账本|cannot open font ledger|database|数据库/i.test(raw)) return "账本不可用";
    if (/journal|snapshot|恢复|备份/i.test(raw)) return "恢复记录异常";
    if (/网络|代理|DNS|HTTP/i.test(raw)) return "网络连接";
    return raw ? "其他错误" : "未报告错误";
  }
  // Only copy fixed categories, never paths, raw server errors or source metadata.
  $: report = [
    "FontFerry " + version,
    "系统：" + (/Windows/.test(navigator.userAgent) ? "Windows" : /Macintosh/.test(navigator.userAgent) ? "macOS" : /Linux/.test(navigator.userAgent) ? "Linux" : "未知"),
    "阶段：" + (blocked ? "读取本机状态" : "已启动"),
    "类别：" + category(error),
    "更新通道：" + (blocked ? "未知" : channel === "beta" ? "测试版" : "稳定版"),
    "每日检查设置：" + (blocked || scheduled == null ? "未知" : scheduled ? "已开启" : "已关闭"),
  ].join("\n");
  async function copy() {
    try {
      await navigator.clipboard.writeText(report);
      feedback = "已复制";
    } catch { feedback = "无法访问剪贴板，请选中上方文字复制。"; }
  }
</script>

<details>
  <summary>查看脱敏诊断</summary>
  <pre>{report}</pre>
  <button class="quiet" onclick={copy}>复制诊断信息</button>
  {#if feedback}<span role="status">{feedback}</span>{/if}
</details>

<style>
  details { margin-top: 14px; }
  summary { cursor: pointer; font-weight: 600; }
  pre { user-select: text; white-space: pre-wrap; font: inherit; line-height: 1.6; }
</style>
