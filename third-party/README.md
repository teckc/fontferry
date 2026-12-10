# Tauri plugins

These source snapshots preserve the crates.io versions previously used by
FontFerry. The license files in each directory apply to the corresponding plugin.

| Plugin | Source | Local changes |
| --- | --- | --- |
| Opener | [2.5.5](https://crates.io/crates/tauri-plugin-opener/2.5.5) | Use zbus 6 async proxies for the Unix file manager and portal. |
| Single instance | [2.4.4](https://crates.io/crates/tauri-plugin-single-instance/2.4.4) | Adapt Linux D-Bus initialization and forwarding using the runtime approach from [upstream PR 3759](https://github.com/tauri-apps/plugins-workspace/pull/3759) at commit f88a7fdae2e6467803a5ac7fd5cc58f066b4eb58. |

Remove each Cargo patch once the corresponding crates.io plugin release uses zbus 6.
