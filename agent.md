# RustSync 开发参考

项目目标、首版范围和验收场景在 Trilium 的「设计与计划 → RustSync 项目目标」（`Z3uHq4iAE8e4`）。源码选型和复用注意事项在同级笔记「开源选型与复用注意事项」（`ZZ61gSo1fkqY`）。

开发记录简记在 Trilium「开发记录」（`afs0aPEXi9y7`）的子笔记中。只记改动、验证结果和剩余问题，项目内仅保留 `agent.md`。本次 Windows 测试版记录为 `t5stIpOBm2jJ`。

## 本地参考仓库

以下路径相对于 RustSync 根目录。每个仓库是上一级目录中的独立浅克隆。

| 用途 | 本地路径 | 参考内容 |
| --- | --- | --- |
| 桌面界面 | [Tauri](../tauri/) | WebView 桌面壳、命令和进度通道 |
| 本地索引 | [rusqlite](../rusqlite/) | SQLite 查询和事务 |
| 普通目录差量 | [rsync](../rsync/) · [fast_rsync](../fast_rsync/) · [librsync](../librsync/) | 原版 `match.c`、`checksum.c`，纯 Rust 差量实现，以及大文件的流式方案 |
| 去重仓库 | [Seafile Server](../seafile-server/) · [Seafile 同步客户端](../seafile/) · [FastCDC](../fastcdc-rs/) · [BLAKE3](../BLAKE3/) | Seafile 的 `common/cdc/` 和 `common/block-backend-fs.c`，以及 Rust 切块和校验实现 |
| 设备互联 | [iroh](../iroh/) · [iroh-blobs](../iroh-blobs/) | 设备身份、加密 QUIC、自托管 `iroh-relay`、按哈希传输数据 |
| 网络备选 | [rust-libp2p](../rust-libp2p/) · [Syncthing](../syncthing/) | 局域网发现、打洞、中继和索引交换设计 |
| 跨网测试 | [EasyTier](../easytier/) | 个人设备与 NAS 的虚拟组网 |

复制或移植上游源码时查所用文件的许可。rsync 的 `match.c` 和 `checksum.c` 为 GPL-3.0-or-later，Seafile Server 核心为 AGPLv3，Seafile 同步客户端仓库标明 GPLv2。发布前核对许可兼容性和源码义务。
