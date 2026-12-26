import { expect, test, type Page } from "@playwright/test";
import catalog from "../../catalog/builtin/catalog.json" with { type: "json" };

async function start(page: Page, managed = false) {
  await page.addInitScript(({ fonts, managed }) => {
    const fontId = "fira-code";
    let mode = "manual";
    let failSave = true;
    let version = "6.2";
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {
      invoke: async (command: string, args: Record<string, unknown>) => {
        if (command === "dashboard") return {
          fonts, activities: [], statuses: [], scheduleEnabled: true,
          trackedIds: managed ? [fontId] : [], updateModes: { [fontId]: mode },
          installed: managed ? [{
            fontId, version, variantIds: ["standard"], ownedFiles: ["/private/font.ttf"],
            previous: { version: "6.1" },
          }] : [],
          userSourceIds: managed ? ["inter"] : [],
        };
        if (command === "check_updates" && managed) {
          version = "6.3";
          return { statuses: [{ fontId, currentVersion: version, availableVersion: version, updateAvailable: false }], failures: [] };
        }
        if (command === "set_automatic" && args.fontId === fontId) {
          if (failSave) { failSave = false; throw new Error("写入失败"); }
          mode = args.enabled ? "automatic" : "manual";
          return;
        }
        if (command === "rollback_font" && args.fontId === fontId) {
          version = "6.1";
          mode = "paused";
          return;
        }
        if (command === "prepare_font_install" && args.fontId === "jetbrains-mono"
          && JSON.stringify(args.variantIds) === '["nl"]') {
          return { version: args.version, assetNames: ["jetbrains.zip"], identity: "preview" };
        }
        throw new Error("unexpected command: " + command);
      }
    }});
  }, { fonts: catalog.fonts, managed });
  await page.goto("/");
  await expect(page.getByRole("button", { name: "浏览字体" })).toBeVisible();
}

test("first use, real catalog filters and keyboard navigation", async ({ page }, info) => {
  await page.setViewportSize({ width: 920, height: 620 });
  await start(page);
  await expect(page.getByRole("button", { name: "检查字体更新" })).toHaveCount(0);
  const sample = page.getByRole("img", { name: /字样/ });
  await expect(sample).toHaveCount(4);
  await expect.poll(() => sample.evaluateAll(els => els.every(e => (e as HTMLImageElement).naturalWidth > 0))).toBe(true);
  await page.screenshot({ path: info.outputPath("start.png") });
  await page.getByRole("button", { name: "浏览字体" }).click();
  await page.getByRole("button", { name: "编程", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Inter" })).toHaveCount(0);
  await page.screenshot({ path: info.outputPath("catalog.png") });
  await page.getByLabel("搜索字体").fill("jetbrains");
  const card = page.getByRole("button", { name: /JetBrains Mono/ });
  await card.click();
  await expect(page.getByRole("button", { name: "关闭" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(card).toBeFocused();
  expect(await page.evaluate(() => document.body.scrollWidth)).toBeLessThanOrEqual(920);
});

test("failed grant is not shown as active, rollback pauses automatic updates", async ({ page }, info) => {
  await page.setViewportSize({ width: 1180, height: 760 });
  await start(page, true);
  await page.getByRole("button", { name: /Fira Code/ }).click();
  const grant = page.getByRole("checkbox", { name: /自动安装此字体/ });
  await grant.click();
  await expect(page.getByRole("dialog")).toContainText("写入失败");
  await expect(grant).not.toBeChecked();
  await grant.click();
  await expect(grant).toBeChecked();
  await page.screenshot({ path: info.outputPath("managed.png") });
  page.once("dialog", d => d.accept());
  await page.getByRole("button", { name: "恢复至 6.1" }).click();
  await expect(grant).not.toBeChecked();
  await expect(page.getByRole("dialog")).toContainText("恢复上一版后已暂停");
  await page.keyboard.press("Escape");
  await expect(page.getByRole("button", { name: /Fira Code/ })).toContainText("已暂停");
});

test("portable selections omit paths and authorize no downloads", async ({ page }) => {
  await start(page, true);
  await page.getByText("换电脑 · 字体清单").click();
  await expect(page.getByLabel(/本机清单/)).toHaveValue("fira-code 6.2 standard");
  await page.getByLabel(/粘贴另一台/).fill([
    "fira-code 6.2 standard", "jetbrains-mono v2.304 nl",
    "jetbrains-mono v2.304 standard", "inter v4.1 standard", "unknown v1 https://example.org",
    "maple-mono v1 invalid",
  ].join("\n"));
  await expect(page.getByRole("button", { name: /已一致/ })).toBeDisabled();
  await expect(page.getByRole("alert")).toHaveCount(4);
  await page.getByRole("button", { name: /JetBrains Mono/ }).click();
  await page.getByRole("button", { name: "核对清单版本" }).click();
  await expect(page.getByRole("dialog")).toContainText("确认安装 v2.304");
  await page.getByRole("button", { name: "改用最新版本" }).click();
  await expect(page.getByRole("button", { name: "确认安装" })).toHaveCount(0);
});

test("a locked ledger leaves an actionable window, not an empty library", async ({ page }) => {
  await page.addInitScript(() => {
    let blocked = true;
    Object.defineProperty(window, "__TAURI_INTERNALS__", { value: {
      invoke: async () => {
        if (blocked) { blocked = false; throw new Error("账本正在使用"); }
        return { fonts: [], installed: [], statuses: [], activities: [], trackedIds: [] };
      }
    }});
  });
  await page.goto("/");
  await expect(page.getByRole("alert")).toContainText("账本正在使用");
  await expect(page.getByRole("button", { name: "浏览字体" })).toHaveCount(0);
  await page.getByRole("button", { name: "重新读取" }).click();
  await expect(page.getByRole("button", { name: "浏览字体" })).toBeVisible();
});

test("a separate scheduled update refreshes both the row and openable details", async ({ page }) => {
  await start(page, true);
  const row = page.getByRole("button", { name: /Fira Code/ });
  await expect(row).toContainText("6.2");
  await page.getByRole("button", { name: "检查字体更新" }).click();
  await expect(row).toContainText("6.3 · 未发现更新");
  await row.click();
  await expect(page.getByRole("dialog").getByText("6.3", { exact: true })).toHaveCount(2);
});
