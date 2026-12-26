<script lang="ts">
  import { Channel, invoke } from "@tauri-apps/api/core";
  import { onMount } from "svelte";
  import type {
    Dashboard,
    FontDefinition,
    InstallCandidate,
    InstallReport,
    InstallStage,
    InstalledFont,
    NetworkProbe,
    UpdateStatus,
    UpdateMode,
  } from "./types";

  type Page = "dashboard" | "catalog" | "sources" | "activity" | "settings";
  type Theme = "system" | "light" | "dark";
  import type { Operation } from "./operations";
  import Diagnostics from "./components/Diagnostics.svelte";
  import FontDetails from "./components/FontDetails.svelte";
  import Specimen from "./components/Specimen.svelte";
  import FontList from "./components/FontList.svelte";
  import { version as appVersion } from "../../package.json";
  let requestedVersion: string | null = null;
  import ActivityPage from "./components/ActivityPage.svelte";

  let page: Page = "dashboard";
  let data: Dashboard = { fonts: [], installed: [], statuses: [], activities: [] };
  let selected: FontDefinition | null = null;
  let loading = true;
  let blocked = false;
  let message = "";
  let error = "";
  let query = "";
  let policy = "all";
  let topic = "";
  let management = "all";
  let sortOrder = "name";
  let licenseAccepted = false;
  let selectedVariants: string[] = [];
  let candidate: InstallCandidate | null = null;
  let installFailureKind = "";
  let failedChecks: string[] = [];
  let scheduleEnabled = false;
  let sourceKind = "github";
  let sourceId = "";
  let sourceName = "";
  let sourceRepository = "";
  let sourceAssetPattern = ".*\\.(zip|7z|tar\\.gz)$";
  let sourceHomepage = "";
  let manualVersion = "";
  let updateChannel = "stable";
  let channelLoaded = false;
  let savingChannel = false;
  let githubProxyPort: number | undefined;
  let savingProxy = false;
  let networkProbe: NetworkProbe | null = null;
  let returnFontId: string | null = null;
  let appUpdateVersion: string | null = null;
  let theme: Theme = "system";
  let operation: Operation | null = null;

  const navigation: { id: Page; label: string; symbol: string }[] = [
    { id: "dashboard", label: "概览", symbol: "◫" },
    { id: "catalog", label: "字体", symbol: "Aa" },
    { id: "sources", label: "添加字体", symbol: "+" },
    { id: "activity", label: "记录", symbol: "↻" },
    { id: "settings", label: "设置", symbol: "⚙" },
  ];

  onMount(() => {
    const savedTheme = localStorage.getItem("fontferry-theme");
    if (savedTheme === "light" || savedTheme === "dark") theme = savedTheme;
    applyTheme();
    void load().then(() => {
      const id = localStorage.getItem("fontferry-retry-font");
      localStorage.removeItem("fontferry-retry-font");
      const font = data.fonts.find((item) => item.id === id);
      if (!blocked && font) {
        page = "catalog";
        openFont(font);
      }
    });
  });

  function applyTheme() {
    if (theme === "system") {
      document.documentElement.removeAttribute("data-theme");
      localStorage.removeItem("fontferry-theme");
    } else {
      document.documentElement.dataset.theme = theme;
      localStorage.setItem("fontferry-theme", theme);
    }
  }

  function changeTheme() {
    applyTheme();
  }

  async function changeUpdateChannel() {
    if (savingChannel || operation) return;
    const previous = data.updateChannel ?? "stable";
    savingChannel = true;
    error = "";
    appUpdateVersion = null;
    message = "";
    try {
      await invoke("set_update_channel", { channel: updateChannel });
      data.updateChannel = updateChannel === "beta" ? "beta" : "stable";
    } catch (cause) {
      updateChannel = previous;
      error = String(cause);
    } finally {
      savingChannel = false;
    }
  }

  async function saveGithubProxy(event: SubmitEvent) {
    event.preventDefault();
    if (savingProxy || operation) return;
    const port = githubProxyPort ?? null;
    savingProxy = true;
    error = "";
    message = "";
    try {
      await invoke("set_github_proxy_port", { port });
      data.githubProxyPort = port;
      if (returnFontId) localStorage.setItem("fontferry-retry-font", returnFontId);
      message = "代理设置已保存，重启字渡后生效。";
    } catch (cause) {
      error = String(cause);
    } finally {
      savingProxy = false;
    }
  }

  async function testGithubNetwork() {
    if (operation || savingProxy) return;
    error = "";
    operation = { kind: "check-network", title: "正在测试 GitHub 连接", detail: "分别测试版本查询和字体下载。" };
    networkProbe = null;
    try {
      networkProbe = await invoke<NetworkProbe>("probe_github_network", { port: githubProxyPort ?? null });
    } catch (cause) {
      error = String(cause);
    } finally {
      operation = null;
    }
  }

  function configureNetwork(fontId: string) {
    returnFontId = fontId;
    selected = null;
    page = "settings";
    error = "";
    message = "";
  }

  function returnToFont() {
    const font = data.fonts.find((font) => font.id === returnFontId);
    returnFontId = null;
    page = "catalog";
    if (font) openFont(font);
  }

  async function load() {
    loading = true;
    error = "";
    try {
      data = await invoke<Dashboard>("dashboard");
      blocked = false;
      scheduleEnabled = data.scheduleEnabled ?? false;
      githubProxyPort = data.githubProxyPort ?? undefined;
      if (!channelLoaded) {
        updateChannel = data.updateChannel === "beta" ? "beta" : "stable";
        channelLoaded = true;
      }
    } catch (cause) {
      blocked = true;
      selected = null;
      error = String(cause);
    } finally {
      loading = false;
    }
  }

  // The daily task runs in a different process. A remote version check is
  // not evidence that this window still has the current ownership record.
  async function syncLibrary(background = false) {
    const before = data;
    const fresh = await invoke<Dashboard>("dashboard");
    if (background && (operation || loading || before !== data)) return;
    const current = selected && installed(selected.id);
    data = fresh;
    if (selected && current?.version !== installed(selected.id)?.version) {
      openFont(selected);
      message = "本机字体版本已变更，请重新核对。";
    }
  }

  async function onFocus() {
    if (blocked || loading || operation || !data.installed.length) return;
    try {
      await syncLibrary(true);
    } catch (cause) {
      if (!operation) error = String(cause);
    }
  }

  function installed(fontId: string): InstalledFont | undefined {
    return data.installed.find((item) => item.fontId === fontId);
  }

  function status(fontId: string): UpdateStatus | undefined {
    return data.statuses.find((item) => item.fontId === fontId);
  }

  function openFont(font: FontDefinition) {
    requestedVersion = null;
    selected = font;
    candidate = null;
    installFailureKind = "";
    licenseAccepted = false;
    const savedVariants = installed(font.id)?.variantIds;
    const desktopVariants = font.variants.filter((variant) => !variant.webOnly);
    selectedVariants = savedVariants?.length
      ? savedVariants.slice()
      : desktopVariants.filter((variant) => variant.default || desktopVariants.length === 1).map((variant) => variant.id);
    message = "";
    error = "";
    manualVersion = status(font.id)?.currentVersion ?? "";
  }

  function toggleVariant(id: string) {
    candidate = null;
    selectedVariants = selectedVariants.includes(id)
      ? selectedVariants.filter((item) => item !== id)
      : [...selectedVariants, id];
  }

  async function check(fontId: string) {
    if (operation) return;
    operation = {
      kind: "check-fonts",
      title: "正在检查字体更新",
      detail: "正在连接字体来源并比较版本，请稍候。",
    };
    error = "";
    message = "";
    candidate = null;
    installFailureKind = "";
    try {
      const result = await invoke<UpdateStatus>("check_font", { fontId });
      if (installed(fontId)) await syncLibrary();
      if (installed(fontId) && installed(fontId)?.version !== result.currentVersion) {
        message = "检查期间本机版本已变更，请重新检查。";
        return;
      }
      data.statuses = [...data.statuses.filter((item) => item.fontId !== fontId), result];
      failedChecks = failedChecks.filter((id) => id !== fontId);
      const pageTracked = data.fonts.find((font) => font.id === fontId)?.versionProvider.type === "httpFingerprint";
      if (result.packageIssue) {
        message = "已检查发布，当前规格不可用";
      } else if (pageTracked) {
        message = !result.currentVersion ? "已检查官方下载页" : result.updateAvailable ? "官方下载页有变化" : "官方下载页未检测到变化";
      } else {
        message = result.updateAvailable ? `发现 ${result.availableVersion}` : "未发现可确认的新版本";
      }
    } catch (cause) {
      failedChecks = [...failedChecks.filter((id) => id !== fontId), fontId];
      data.statuses = data.statuses.map((item) => item.fontId === fontId ? { ...item, fromCache: true } : item);
      installError(cause, "检查版本");
    } finally {
      operation = null;
    }
  }

  async function checkAllUpdates() {
    if (operation) return;
    operation = {
      kind: "check-fonts",
      title: "正在检查我的字体",
      detail: "正在连接字体来源并比较版本，请稍候。",
    };
    error = "";
    message = "";
    try {
      const result = await invoke<{ statuses: UpdateStatus[]; failures: string[] }>(
        "check_updates",
      );
      if (data.installed.length) await syncLibrary();
      const live = result.statuses.filter(item => !installed(item.fontId) || installed(item.fontId)?.version === item.currentVersion);
      const refreshedIds = new Set(live.map((item) => item.fontId));
      const failedIds = new Set(result.failures);
      failedChecks = [...failedIds];
      data.statuses = [
        ...data.statuses.filter((item) => !refreshedIds.has(item.fontId))
          .map((item) => failedIds.has(item.fontId) ? { ...item, fromCache: true } : item),
        ...live,
      ];
      message = result.failures.length
        ? `检查完成，${result.failures.length} 个来源检查失败：${data.fonts.filter((font) => failedIds.has(font.id)).map((font) => font.name).join("、")}`
        : live.length !== result.statuses.length ? "检查期间本机版本已变更，请重新检查。" : "字体更新检查完成";
    } catch (cause) {
      error = String(cause);
      message = "";
    } finally {
      operation = null;
    }
  }

  const stageNames: Record<InstallStage, string> = { check: "检查版本", download: "下载字体", verify: "验证字体", register: "安装到系统" };

  function installError(cause: unknown, phase: string) {
    const failure = cause as { kind?: string; message?: string } | null;
    installFailureKind = failure?.kind ?? "";
    const detail = failure?.message ?? String(cause);
    error = `${phase}失败：${detail}`;
  }

  async function previewInstall(font: FontDefinition) {
    if (operation || (font.license.requiresAcceptance && !licenseAccepted)) return;
    candidate = null;
    error = "";
    message = "";
    installFailureKind = "";
    operation = { kind: "check-fonts", title: "正在查找可安装版本", detail: font.name };
    try {
      candidate = await invoke<InstallCandidate>("prepare_font_install", {
        fontId: font.id,
        version: requestedVersion,
        variantIds: selectedVariants,
      });
    } catch (cause) {
      installError(cause, "查找版本");
    } finally {
      operation = null;
    }
  }

  async function install(font: FontDefinition) {
    if (operation || (font.license.requiresAcceptance && !licenseAccepted)) return;
    const approved = candidate;
    if (!approved) return;
    let phase = stageNames.check;
    operation = {
      kind: "install-font",
      title: `正在安装 ${font.name}`,
      detail: phase,
    };
    error = "";
    message = "";
    try {
      const progress = new Channel<InstallStage>((stage) => {
        phase = stageNames[stage];
        if (operation?.kind === "install-font") operation = { ...operation, detail: phase };
      });
      const report = await invoke<InstallReport>("install_font", {
        input: {
          fontId: font.id,
          version: approved.version,
          candidate: approved.identity,
          variantIds: selectedVariants,
          acceptLicense: licenseAccepted,
        },
        progress,
      });
      candidate = null;
      requestedVersion = null;
      data.installed = [...data.installed.filter((item) => item.fontId !== font.id), report.installed];
      data.statuses = data.statuses.filter((item) => item.fontId !== font.id);
      if (report.cleanupPending) {
        installFailureKind = "recovery";
        message = `已安装 ${report.installed.version}，有待清理的文件。请保留日志和备份。`;
        error = report.cleanupPending;
      } else {
        message = `安装完成：${report.installed.version} · ${report.families.join("、")}`;
        await load();
      }
    } catch (cause) {
      installError(cause, phase);
      if (installFailureKind !== "network") candidate = null;
      if (installFailureKind === "candidateChanged") {
        data.statuses = data.statuses.filter((item) => item.fontId !== font.id);
      }
      message = "";
    } finally {
      operation = null;
    }
  }

  async function remove(font: Pick<FontDefinition, "id" | "name">) {
    if (operation) return;
    if (!window.confirm(`卸载由字渡安装的 ${font.name}？`)) return;
    operation = { kind: "remove-font", title: `正在卸载 ${font.name}`, detail: "只移除由字渡管理的字体文件。" };
    error = "";
    message = "";
    try {
      await invoke("uninstall_font", { fontId: font.id });
      selected = null;
      await load();
      message = "已卸载字渡管理的字体文件";
    } catch (cause) {
      error = String(cause);
    } finally {
      operation = null;
    }
  }

  async function rollback(font: Pick<FontDefinition, "id" | "name">) {
    if (operation || !window.confirm(`将 ${font.name} 恢复到上一版？恢复前会暂停该字体的自动安装。`)) return;
    candidate = null;
    requestedVersion = null;
    operation = { kind: "rollback-font", title: `正在恢复 ${font.name}`, detail: "正在恢复上一版本，请稍候。" };
    error = "";
    message = "";
    try {
      await invoke("rollback_font", { fontId: font.id });
      await load();
      selectedVariants = installed(font.id)?.variantIds.slice() ?? [];
      message = "已恢复上一版本，自动安装已暂停";
    } catch (cause) {
      await load();
      error = [String(cause), error].filter(Boolean).join(" · ");
    } finally {
      operation = null;
    }
  }

  async function setAutomatic(fontId: string, enabled: boolean) {
    if (operation) return;
    error = "";
    message = "";
    operation = { kind: "set-automatic", title: "保存更新方式", detail: selected?.name ?? "" };
    try {
      await invoke("set_automatic", { fontId, enabled });
      data.updateModes = { ...data.updateModes, [fontId]: enabled ? "automatic" : "manual" };
      message = enabled ? "已允许自动安装此字体的更新" : "已改为手动确认";
    } catch (cause) {
      error = String(cause);
    } finally {
      operation = null;
    }
  }

  const modeLabels: Record<UpdateMode, string> = {
    manual: "手动确认", automatic: "自动安装", paused: "已暂停", changed: "来源已变更",
  };

  async function saveSource() {
    if (operation) return;
    message = "";
    error = "";
    const id = sourceId.trim();
    const notifyOnly = sourceKind === "metadata";
    const repository = sourceRepository.trim().replace(/^https:\/\/github\.com\//i, "").replace(/\/(?:releases\/?)?$/, "").replace(/\.git$/i, "");
    const homepage = notifyOnly ? sourceHomepage.trim() : `https://github.com/${repository}`;
    if (!/^[a-z0-9][a-z0-9-]{0,62}[a-z0-9]$/.test(id)) {
      error = "唯一名称请用 2–64 位小写字母、数字或中划线，首尾不能是中划线。";
      return;
    }
    if (notifyOnly ? !/^https:\/\//i.test(homepage) : !/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(repository)) {
      error = notifyOnly ? "请填写公开 HTTPS 地址。" : "请粘贴 GitHub 仓库链接，或输入 owner/repository。";
      return;
    }
    const replace = data.userSourceIds?.includes(id) ?? false;
    if (installed(id) || (!replace && data.fonts.some(font => font.id === id))) {
      error = "这个唯一名称已被内置或已安装的字体使用，请换一个名称。";
      return;
    }
    if (replace && !window.confirm(`替换自定义来源「${id}」？原有版本记录和许可确认将清除。`)) return;
    const definition: FontDefinition = {
      id,
      name: sourceName.trim(),
      description: "用户添加的字体",
      homepage,
      license: {
        name: "上游许可（请在来源页核对）",
        url: homepage,
        spdx: null,
        revision: "user-source-v1",
        requiresAcceptance: true,
        redistributionAllowed: false,
      },
      versionProvider:
        sourceKind === "github"
          ? { type: "githubRelease", repository, channel: "stable" }
          : { type: "httpFingerprint", url: homepage },
      artifactProvider:
        sourceKind === "github" ? { type: "githubAsset", repository } : null,
      deliveryPolicy: notifyOnly ? "notifyOnly" : "autoInstall",
      versionPolicy: notifyOnly ? {} : { upstreamLatest: true },
      variants: notifyOnly
        ? []
        : [
            {
              id: "default",
              name: "默认文件",
              description: "使用符合下载文件匹配规则的文件",
              assetPattern: sourceAssetPattern,
              default: true,
            },
          ],
      platforms: ["windows", "macos", "linux"],
    };
    operation = { kind: "save-source", title: "核对字体来源", detail: homepage };
    try {
      await invoke("save_source", { definition, replace });
      await load();
      const added = data.fonts.find(font => font.id === id);
      if (!added || blocked) return;
      sourceId = sourceName = sourceRepository = sourceHomepage = "";
      topic = query = "";
      policy = management = "all";
      page = "catalog";
      openFont(added);
    } catch (cause) {
      error = String(cause);
    } finally {
      operation = null;
    }
  }

  async function setSchedule() {
    if (operation) return;
    operation = { kind: "save-schedule", title: "保存每日检查设置", detail: "正在更新系统计划任务。" };
    try {
      error = "";
      message = "";
      await invoke<string>("set_schedule", {
        input: { enabled: scheduleEnabled },
      });
      data.scheduleEnabled = scheduleEnabled;
      message = scheduleEnabled ? "每日检查已启用" : "每日检查已关闭";
    } catch (cause) {
      try {
        data = await invoke<Dashboard>("dashboard");
      } catch {
        data.scheduleEnabled = null;
      }
      error = String(cause);
      scheduleEnabled = data.scheduleEnabled ?? false;
    } finally {
      operation = null;
    }
  }

  async function saveManualVersion(font: FontDefinition) {
    if (operation) return;
    error = "";
    message = "";
    operation = { kind: "save-version", title: "正在保存版本", detail: font.name };
    try {
      await invoke("set_manual_version", {
        fontId: font.id,
        version: manualVersion || null,
      });
      message = font.versionProvider.type === "httpFingerprint" ? "已记录下载页状态" : "已保存当前版本";
      await load();
    } catch (cause) {
      error = String(cause);
    } finally {
      operation = null;
    }
  }

  async function checkAppUpdate() {
    if (operation || savingChannel) return;
    operation = {
      kind: "check-app",
      title: "正在检查字渡更新",
      detail: "正在连接更新服务器并检查当前通道。",
    };
    error = "";
    message = "";
    try {
      appUpdateVersion = null;
      const update = await invoke<{ available: boolean; version: string | null }>(
        "check_app_update",
        { channel: updateChannel },
      );
      message = update.available
        ? `字渡 ${update.version} 可用`
        : "字渡已是当前更新通道的最新版本";
      appUpdateVersion = update.available ? update.version : null;
    } catch (cause) {
      error = String(cause);
      message = "";
    } finally {
      operation = null;
    }
  }

  async function installAppUpdate() {
    if (operation || savingChannel || !appUpdateVersion) return;
    const version = appUpdateVersion;
    appUpdateVersion = null;
    operation = {
      kind: "install-app",
      title: "正在下载字渡更新",
      detail: "正在下载并验证更新包。完成前请不要关闭字渡。",
    };
    error = "";
    message = "";
    try {
      const installed = await invoke<boolean>("install_app_update", {
        channel: updateChannel, version,
      });
      message = installed
        ? "更新已开始安装；请按系统提示完成或重新启动字渡"
        : "没有可安装的程序更新";
    } catch (cause) {
      error = String(cause);
      message = "";
    } finally {
      operation = null;
    }
  }

  $: filteredFonts = data.fonts.filter((font) => {
    const text = [font.name, font.id, font.description, ...(font.tags ?? []), ...(font.variants ?? []).map(v => v.name)].join(" ").toLowerCase();
    const managed = data.installed.some((item) => item.fontId === font.id);
    const hasUpdate = data.statuses.some((item) => item.fontId === font.id && item.updateAvailable);
    return (
      (!topic || font.tags?.includes(topic)) && text.includes(query.trim().toLowerCase()) &&
      (management === "all" || (management === "managed" && managed) || (management === "unmanaged" && !managed) || (management === "updates" && hasUpdate)) &&
      (policy === "all" || font.deliveryPolicy === policy)
    );
  }).sort((left, right) => {
    if (sortOrder === "updates") {
      const delta = Number(data.statuses.some((item) => item.fontId === right.id && item.updateAvailable)) - Number(data.statuses.some((item) => item.fontId === left.id && item.updateAvailable));
      if (delta) return delta;
    }
    return left.name.localeCompare(right.name, "zh-CN", { numeric: true });
  });
  $: myFonts = data.installed.map(item => ({
    item,
    font: data.fonts.find(font => font.id === item.fontId),
    update: data.statuses.find(status => status.fontId === item.fontId),
    mode: data.updateModes?.[item.fontId] ?? "manual",
  }));
  $: tracked = (data.trackedIds ?? data.statuses.filter(item => item.currentVersion).map(item => item.fontId))
    .filter(id => !data.installed.some(font => font.fontId === id))
    .map(id => ({ font: data.fonts.find(f => f.id === id), status: data.statuses.find(s => s.fontId === id) }));
  $: updateCount = data.statuses.filter(item => item.currentVersion && item.updateAvailable && !item.fromCache).length;
  $: suggestions = ["smiley-sans", "maple-mono", "lxgw-wenkai", "inter", "fira-code", "jetbrains-mono"]
    .flatMap(id => data.fonts.filter(font => font.id === id && !data.userSourceIds?.includes(id))).slice(0, 4);
  $: topics = [...new Set(data.fonts.flatMap(font => font.tags ?? []))];
</script>

<svelte:window onfocus={onFocus} />

<svelte:head>
  <title>FontFerry</title>
</svelte:head>

<div class="shell" inert={!!selected}>
  <aside inert={loading || blocked}>
    <div class="brand">
      <div class="brandmark" aria-hidden="true">
        <span>字</span>
      </div>
      <div><strong>字渡</strong><small>FontFerry</small></div>
    </div>
    <nav aria-label="主导航">
      {#each navigation as item}
        <button class:active={page === item.id} onclick={() => (page = item.id)}>
          <span>{item.symbol}</span>{item.label}
          {#if item.id === "dashboard" && updateCount}<b>{updateCount}</b>{/if}
        </button>
      {/each}
    </nav>
  </aside>

  <main>
    <header>
      <div>
        <h1>{navigation.find((item) => item.id === page)?.label}</h1>
      </div>
      {#if !loading && !blocked && data.trackedIds?.length !== 0}
        <button class="primary" onclick={checkAllUpdates} disabled={operation !== null}>
          {#if operation?.kind === "check-fonts"}<span class="button-spinner"></span>{/if}
          {operation?.kind === "check-fonts" ? "正在检查…" : "检查字体更新"}
        </button>
      {/if}
    </header>

    {#if error}
      <div class="notice error" role="alert"><span>!</span><div><strong>操作失败</strong><p>{error}</p></div></div>
    {/if}
    {#if message}
      <div class="notice success" role="status" aria-live="polite"><span>✓</span><p>{message}</p></div>
    {/if}
    {#if operation}
      <div class="operation-status" role="status" aria-live="polite" data-testid="operation-status">
        <span class="operation-spinner" aria-hidden="true"></span>
        <div class="operation-copy">
          <strong>{operation.title}</strong>
          <p>{operation.detail}</p>
          <span class="operation-track" aria-hidden="true"><i></i></span>
        </div>
      </div>
    {/if}

    {#if loading}
      <section class="loading"><div></div><p>正在读取字体状态…</p></section>
    {:else if blocked}
      <section class="panel">
        <h2>暂时无法读取本机字体状态</h2>
        <p>若另一个任务正在运行，请等它结束后重试。若账本或恢复日志出现问题，请保留数据库、日志和备份，不要删除后重新安装。</p>
        <button class="primary" onclick={load}>重新读取</button>
        <Diagnostics {error} {blocked} channel={updateChannel} scheduled={data.scheduleEnabled} />
      </section>
    {:else if page === "dashboard"}
      {#if !myFonts.length}
        <section class="first-use">
          <p class="eyebrow">FONTFERRY　/　字渡</p>
          <h2>从常用的字体开始</h2>
          <p>直接从作者处获取，仅安装给当前用户。已有字体不会被接管。</p>
          <button class="primary" onclick={() => (page = "catalog")}>浏览字体</button>
        </section>
        <section class="starter-grid" aria-label="推荐字体">
          {#each suggestions as font}
            <button onclick={() => openFont(font)}>
              <div class="card-top"><strong>{font.name}</strong><small>{font.tags?.join(" · ")}</small></div>
              {#if !data.userSourceIds?.includes(font.id)}<Specimen id={font.id} />{/if}
            </button>
          {/each}
        </section>
      {:else}
        <section class="panel">
          <div class="panel-title"><div><h2>我的字体 · {myFonts.length}</h2>
            <p>{data.scheduleEnabled === null ? "每日检查状态待确认" : data.scheduleEnabled ? "每日检查已开启" : "每日检查已关闭"} · {updateCount} 项可用更新</p></div>
            <button class="quiet" onclick={() => (page = "catalog")}>浏览字体</button>
          </div>
          <div class="rows">
            {#each myFonts as { item, font, update, mode } (item.fontId)}
              {#if font}
                <button class="font-row" onclick={() => openFont(font)}>
                  <span class="font-avatar">{font.name.slice(0, 1)}</span>
                  <span class="grow"><strong>{font.name}</strong>
                    <small>{item.version} · {failedChecks.includes(item.fontId) ? "检查失败" : update?.packageIssue ? "规格不可用" : !update ? "尚未检查" : (update.fromCache ? "上次检查：" : "") + (update.updateAvailable ? "可更新至 " + update.availableVersion : !update.availableVersion ? "无可用版本" : "未发现更新")}</small>
                  </span>
                  {#if item.previous}<small>可恢复 {item.previous.version}</small>{/if}
                  <span class="pill">{mode === "automatic" && !data.scheduleEnabled ? "等待每日检查" : modeLabels[mode]}</span>
                </button>
              {:else}
                <div class="font-row">
                  <span class="grow"><strong>{item.fontId} · {item.version}</strong><small>来源不可用，保留本机管理记录</small></span>
                  {#if item.previous}<button class="quiet" disabled={!!operation} onclick={() => rollback({ id: item.fontId, name: item.fontId })}>恢复至 {item.previous.version}</button>{/if}
                  <button class="quiet" disabled={!!operation} onclick={() => remove({ id: item.fontId, name: item.fontId })}>移除管理文件</button>
                </div>
              {/if}
            {/each}
          </div>
        </section>
      {/if}
      {#if tracked.length}
        <section class="panel tracked"><h2>版本提醒</h2>
          {#each tracked as { font, status }}
            {#if font}<button class="font-row" onclick={() => openFont(font)}>{font.name} · {failedChecks.includes(font.id) ? "检查失败" : !status ? "尚未检查" : (status.fromCache ? "上次检查：" : "") + (status.updateAvailable ? "有变化" : "未发现更新")}</button>{/if}
          {/each}
        </section>
      {/if}
      {#each failedChecks as id}
        {@const font = data.fonts.find(f => f.id === id)}
        {#if font && !myFonts.length && !suggestions.includes(font)}<button class="quiet" onclick={() => openFont(font)}>{font.name} · 重试</button>{/if}
      {/each}
      <FontList {data} open={(font, version, variants) => {
        openFont(font);
        requestedVersion = version;
        selectedVariants = variants.slice();
      }} />
    {:else if page === "catalog"}
      <div class="topics" role="group" aria-label="按用途筛选">
        {#each ["", ...topics] as tag}
          <button aria-pressed={topic === tag} onclick={() => (topic = tag)}>{tag || "全部"}</button>
        {/each}
      </div>
      <section class="toolbar catalog-toolbar">
        <input aria-label="搜索字体" bind:value={query} placeholder="搜索字体、ID 或描述…" />
        <select aria-label="管理状态" bind:value={management}>
          <option value="all">全部字体</option>
          <option value="managed">字渡管理</option>
          <option value="updates">有可用更新</option>
          <option value="unmanaged">未由字渡管理</option>
        </select>
        <select aria-label="排序方式" bind:value={sortOrder}>
          <option value="name">名称排序</option>
          <option value="updates">更新优先</option>
        </select>
        <select aria-label="更新方式" bind:value={policy}>
          <option value="all">全部更新方式</option>
          <option value="autoInstall">可安装</option>
          <option value="notifyOnly">只提醒</option>
        </select>
      </section>
      <p class="catalog-summary">显示 {filteredFonts.length} / {data.fonts.length} 个字体来源 · 已由字渡管理 {data.installed.length} 个</p>
      <section class="catalog-grid">
        {#each filteredFonts as font}
          {@const current = installed(font.id)}
          {@const update = status(font.id)}
          <button class="font-card" onclick={() => openFont(font)}>
            <div class="card-top">
              {#if font.deliveryPolicy === "autoInstall" && !data.userSourceIds?.includes(font.id)}
                <Specimen id={font.id} />
              {:else}
                <span class="font-avatar large">{font.name.slice(0, 1)}</span>
              {/if}
              <span title={font.tags?.join(" · ")} class:reminder={font.deliveryPolicy === "notifyOnly"} class="pill">
                {font.deliveryPolicy === "autoInstall" ? "可安装" : "只提醒"}
              </span>
            </div>
            <h2>{font.name}</h2>
            <code>{font.id}</code>
            <p>{font.description}</p>
            <footer>
              <span>{current ? `已管理 ${current.version}` : "未由字渡管理"}</span>
              {#if update?.currentVersion && update.updateAvailable}<strong>{update.fromCache ? "上次有更新" : "有更新"}</strong>{/if}
            </footer>
          </button>
        {:else}
          <div class="empty catalog-empty"><strong>没有符合条件的字体</strong><p>试试其他名称，或清除筛选条件。</p><button class="quiet" onclick={() => { query = ""; topic = ""; policy = "all"; management = "all"; }}>清除筛选</button></div>
        {/each}
      </section>
    {:else if page === "sources"}
      <section class="split">
        <article class="panel form">
          <div class="panel-title"><div><h2>添加字体</h2><p>保存前连接所填来源核对版本，配置仅保存在本机</p></div><span class="pill reminder">自定义</span></div>
          <label>检查方式
            <select bind:value={sourceKind}>
              <option value="github">GitHub Releases</option>
              <option value="metadata">检查网页是否变化（只提醒）</option>
            </select>
          </label>
          <div class="field-pair">
            <label>唯一名称<input bind:value={sourceId} placeholder="my-font" /></label>
            <label>字体名称<input bind:value={sourceName} placeholder="My Font" /></label>
          </div>
          {#if sourceKind === "github"}
            <label>GitHub 仓库<input bind:value={sourceRepository} placeholder="https://github.com/owner/repository" /></label>
            <label>下载文件匹配规则（高级）<input bind:value={sourceAssetPattern} /></label>
          {:else}
            <label>公开 HTTPS 地址<input bind:value={sourceHomepage} placeholder="https://example.com/font/" /></label>
          {/if}
          <button class="primary" onclick={saveSource} disabled={!!operation || !sourceId.trim() || !sourceName.trim()}>保存来源</button>
        </article>
        <article class="panel guidance">
          <h2>添加前请确认</h2>
          <ul>
            <li>下载地址必须是公开的 HTTPS 地址。</li>
            <li>字渡不会运行字体仓库中的脚本。</li>
            <li>每个选项只应匹配一个下载文件。</li>
            <li>请确认字体许可证允许你的使用方式。</li>
          </ul>
          <p>保存后，字渡会像检查内置字体一样检查这个字体。</p>
        </article>
      </section>
    {:else if page === "activity"}
      <ActivityPage activities={data.activities} />
    {:else if page === "settings"}
      <section class="settings">
        <article class="panel">
          <h2>GitHub 网络代理</h2>
          {#if returnFontId}<button class="quiet" onclick={returnToFont} disabled={operation !== null || savingProxy}>返回字体详情</button>{/if}
          <form class="form" onsubmit={saveGithubProxy}>
            <label>本机 HTTP 代理端口
              <input type="number" min="1" max="65535" step="1" placeholder="自动（推荐）"
                bind:value={githubProxyPort} aria-describedby="github-proxy-help" disabled={savingProxy} />
            </label>
            <p id="github-proxy-help" class="muted">留空会跟随系统网络，兼容常见 TUN / Fake-IP 模式。仅在需要指定本机 HTTP 或混合代理时填写端口，保存后重启字渡。</p>
            <button class="primary" type="submit" disabled={savingProxy || operation !== null || (githubProxyPort ?? null) === (data.githubProxyPort ?? null)}>保存代理设置</button>
            <button class="quiet" type="button" onclick={testGithubNetwork} disabled={savingProxy || operation !== null}>测试连接</button>
          </form>
          {#if networkProbe}
            <div role="status">
              <p>版本查询：{networkProbe.releasesError ?? "可连接"}</p>
              <p>字体下载：{networkProbe.downloadError ?? "可连接"}</p>
            </div>
          {/if}
        </article>
        <article class="panel">
          <h2>后台检查</h2>
          {#if data.scheduleEnabled === null}<p role="status">上次计划任务操作未完成，实际状态尚未确认。请选择目标状态并重新保存。</p>{/if}
          <label class="switch-row"><span><strong>每天检查我的字体</strong><small>关闭窗口后仍会检查。默认只提醒，只有在字体详情中明确允许的字体才会自动安装。</small></span><input type="checkbox" bind:checked={scheduleEnabled} disabled={!!operation} /></label>
          <button class="primary" onclick={setSchedule} disabled={!!operation}>保存</button>
        </article>
        <article class="panel">
          <h2>程序更新 · {appVersion}</h2>
          <div class="setting-row"><span><strong>更新通道</strong><small>候选构建不推送到更新通道。未提供更新清单时请查看发行页。</small></span><select aria-label="程序更新通道" bind:value={updateChannel} onchange={changeUpdateChannel} disabled={operation !== null || savingChannel}><option value="stable">稳定版</option><option value="beta">测试版</option></select></div>
          <button class="primary" onclick={checkAppUpdate} disabled={operation !== null}>
            {#if operation?.kind === "check-app"}<span class="button-spinner"></span>{/if}
            {operation?.kind === "check-app" ? "正在检查…" : "检查程序更新"}
          </button>
          {#if appUpdateVersion}
            <button class="quiet" onclick={installAppUpdate} disabled={operation !== null}>
              {#if operation?.kind === "install-app"}<span class="button-spinner"></span>{/if}
              {operation?.kind === "install-app" ? "正在下载…" : `安装更新 ${appUpdateVersion}`}
            </button>
          {/if}
          <p><a href="https://github.com/teckc/fontferry/releases" target="_blank" rel="noreferrer">前往发行页手动下载安装包</a></p>
          <p class="muted">通过系统软件商店安装的版本，请在系统中更新。</p>
          <Diagnostics {error} channel={updateChannel} scheduled={data.scheduleEnabled} />
        </article>
        <article class="panel">
          <h2>字体列表</h2>
          <div class="setting-row"><span><strong>内置字体</strong><small>随字渡提供，离线也可查看</small></span><span class="pill">可用</span></div>
          <p class="muted">目录随应用更新。检查字体更新时只查询已管理和已记录版本的字体。</p>
        </article>
        <article class="panel">
          <h2>外观</h2>
          <div class="setting-row"><span><strong>颜色模式</strong><small>浅色与深色均使用黑白灰配色</small></span>
            <select bind:value={theme} onchange={changeTheme}>
              <option value="system">跟随系统</option>
              <option value="light">浅色</option>
              <option value="dark">深色</option>
            </select>
          </div>
        </article>
      </section>
    {/if}
  </main>
</div>

<FontDetails bind:selected bind:selectedVariants bind:manualVersion bind:licenseAccepted {message} {error} {operation}
  showSpecimen={!!selected && !data.userSourceIds?.includes(selected.id)}
  bind:requestedVersion
  mode={data.updateModes?.[selected?.id ?? ""] ?? "manual"} scheduleEnabled={data.scheduleEnabled} {setAutomatic}
  {candidate} {installFailureKind} {failedChecks} installedFonts={data.installed} statuses={data.statuses}
  {toggleVariant} {check} {previewInstall} {install} {configureNetwork} {remove} {rollback} {saveManualVersion} />
