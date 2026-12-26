# Contributing

开发基线为 Rust 1.97.1、Node.js 24 LTS 和 pnpm 11.9.0。Windows 使用 MSVC
工具链；macOS 需要 Xcode Command Line Tools；Linux 需要 Tauri 2 的 WebKitGTK
构建依赖。

提交前运行：

```text
cargo xtask check
cargo deny check
```

内置字体的维护源是 `catalog/source.json`。确认许可证、发布附件匹配规则及平台支持后，
运行 `node scripts/generate-catalog.mjs` 更新内置目录，再运行 `cargo xtask validate-catalog`。
模板只允许声明现有规格，生成结果保留规格 ID，CI 检查生成结果与提交一致。
目录分支发布物使用目录专用 Ed25519 密钥签名。包含包内文件选择规则的目录使用 schema 2。

单机打包（不生成 updater 制品，示例使用 Bash）：

```bash
pnpm tauri:build --config '{"bundle":{"createUpdaterArtifacts":false}}'
```

完整平台参数和实包检查见 [候选构建](.github/workflows/candidate.yml)。首发或更新目录前可直接探测上游附件，不向系统安装字体：

```bash
cargo run --locked -p fontferry-platform --example probe_catalog -- fira-code inter
```

默认下载并解析默认包；在 ID 前加 `--all-variants` 验证全部桌面变体。稳定 GitHub 来源可显式选择 `versionPolicy.upstreamLatest`，前提是作者维护 Latest 且没有额外版本限制。预发布、受限或特殊来源保留原有版本筛选。避免同时下载大体积中文包。

静态字样由 [渲染脚本](scripts/render-specimen.sh) 生成。Linux 安装 Fontconfig 与 pango-view，运行上面的命令时指定 `FONTFERRY_SPECIMENS` 为空的临时目录。检查 PNG 和 TSV 中的版本、字体家族及覆盖范围，替换 `ui/src/specimens/` 中对应的图片与索引行。不要放入源字体文件。

提交首行采用 `type: 简短说明`，不带 scope 或 BOM；合入前用 `git log --format=%s` 核对。
Linux 文件锁机制回归：`python3 tests/test_operation_lock_fork.py`。

Actions 依赖必须固定到完整 commit SHA。字体文件、商标、签名私钥、平台证书、Token、
数据库、日志及构建产物不得提交。
