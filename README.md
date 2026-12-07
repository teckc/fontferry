# FontFerry

> **字渡 · 跨平台每用户字体更新管理器** · `Tauri 2 · Svelte 5 · Rust`

从原作者的发布源安装、更新与回滚字体，在当前用户范围管理自身安装的字体文件；商业字体或无公开下载来源提供版本提醒与官方获取入口。

[下载 v0.2.0-alpha.8](https://github.com/teckc/fontferry/releases/tag/v0.2.0-alpha.8) · [常见问题](docs/faq.md) · [产品章程](docs/product.md) · [架构约束](docs/architecture.md) · [贡献指南](CONTRIBUTING.md)

## 快速开始

- **直接安装测试版（v0.2.0-alpha.8）**：[Windows x64 安装包](https://github.com/teckc/fontferry/releases/download/v0.2.0-alpha.8/FontFerry_0.2.0-alpha.8_x64-setup.exe) · [macOS / Linux 下载与发行说明](https://github.com/teckc/fontferry/releases/tag/v0.2.0-alpha.8)。打开后在「字体」页搜索目标字体（如「得意黑」），核对版本与许可后点击「确认安装」；后续可在详情页检查更新或回滚至上一版备份。
- **本地开发与校验**（需 Node/pnpm 与 Rust 工具链）：

```bash
pnpm install --frozen-lockfile
pnpm check && pnpm test && pnpm build
cargo xtask check

# 运行桌面界面 / 无界面计划更新
pnpm tauri:dev
fontferry update --eligible --headless
```

## 目录结构

| 路径 | 职责 |
| :--- | :--- |
| `crates/` | Rust 安装引擎、版本源检查、Ed25519 验签与 CLI 核心库 |
| `apps/` / `ui/` | Tauri 2 桌面宿主壳与 Svelte 5 前端界面 |
| `catalog/` | 内置字体源清单（`catalog/source.json`）与生成目录 |
| `xtask/` / `scripts/` | 跨平台构建、签名、发布门禁与维护脚本 |
| `docs/` | 产品章程、架构约束、版本交付单、发布签名规范与常见问题 |

## 交付与索引

| 类别 | 入口 / 说明 | 状态 |
| :--- | :--- | :--- |
| 当前发布 | [v0.2.0-alpha.8](https://github.com/teckc/fontferry/releases/tag/v0.2.0-alpha.8) · [当前版本交付单](docs/milestone.md) | 公开测试版 |
| 目录与签名 | [发布与目录签名](docs/release-signing.md) · [贡献指南](CONTRIBUTING.md) | deb/rpm 由系统包管理器更新 |
| 使用答疑 | [常见问题](docs/faq.md) | 网络代理、更新通道与卸载说明 |

## 维护与许可

- **活动分支**：`main`（内置目录与开发提交规范见 [CONTRIBUTING.md](CONTRIBUTING.md)）。
- **隐私边界**：应用无遥测，不开放本地 localhost API。
- **开源许可**：代码采用 Apache-2.0；字体文件、字体名称与商标遵循各自上游条款，详见 [NOTICE](NOTICE)。
