# RustSync

局域网内浏览、按需拉取远端设备文件的同步工具，Rust 核心 + Tauri 桌面壳。

## 功能

- 发布本地文件夹，仅允许指定设备 ID 的接收端连接
- 接收端同步目录索引，按需下载文件并做 BLAKE3 校验
- 离线缩略图预览，可释放本地正文缓存
- 发布端按需刷新索引（文件改动无需重启）；同步后回收无引用的缓存与缩略图

## 构建

需要 Rust 1.91+（桌面壳依赖 Tauri，需要 1.92+）；构建前端资源需要 Node 20+。

```bash
npm ci
npm run build:ui                  # 生成 desktop-ui/prototype.css 与本地字体/图标资源
cargo build --release             # 命令行
cargo build -p rustsync-desktop   # 桌面应用
```

## 使用

```bash
rustsync --state .rustsync id
rustsync --state .rustsync share <目录> --bind 192.168.1.10:48222 --allow <接收端设备ID>
rustsync --state .rustsync sync <设备ID@IP:端口>
rustsync --state .rustsync list
rustsync --state .rustsync get <相对路径>
rustsync --state .rustsync preview <相对路径>
rustsync --state .rustsync release <相对路径>
```

桌面端状态目录默认在系统应用数据目录，可用 `RUSTSYNC_STATE_DIR` 覆盖。

## 协议与兼容

当前协议为 `rustsync/2`，收发两端需同时升级；开发阶段不保证跨版本兼容。

## 数据与安全

- 状态目录：`index.sqlite3`（索引）、`cache/`（正文）、`previews/`（接收端缩略图）、`share-previews/`（发布端缩略图）、`identity.key`（设备私钥）
- 设备身份是 iroh 的 QUIC 密钥，连接加密；对端必须在授权列表中
- 文件内容按 BLAKE3 校验；缓存与缩略图按索引存活集合回收，闲置 10 分钟后才删除
- 索引刷新靠 size/mtime/创建时间判断文件是否变化；在同尺寸且三个时间戳都被保留的替换下可能识别不到，需要重新发布
- 文件传输逐块 64KB，每块 10 秒空闲超时，不设总期限
- `identity.key` 在 Unix 上权限为 0600；Windows 依赖用户目录 ACL

## 测试

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
npm run test:ui
cargo check -p rustsync-desktop   # 桌面壳
```

## 目录

| 路径 | 内容 |
| --- | --- |
| `src/` | CLI 与核心同步逻辑 |
| `src-tauri/` | Tauri 桌面壳 |
| `desktop-ui/` | 前端页面与桥接 |
| `tests/` | 集成测试 |

## 许可证

尚未确定，发布前补齐。
