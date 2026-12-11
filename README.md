# RustSync

局域网内浏览、按需拉取远端设备文件的同步工具，Rust 核心 + Tauri 桌面壳。

## 功能

- 创建本地共享文件夹，接收端粘贴永久或临时共享码后自动授权
- 接收端同步目录索引，按需下载文件并做 BLAKE3 校验
- 可将整个共享目录同步到离线缓存。文件有旧副本时，通过 FastCDC 复用未变的内容块
- 离线缩略图预览，可释放本地正文缓存
- 发布端按需刷新索引（文件改动无需重启）；同步后回收无引用的缓存与缩略图
- 同一共享的已授权成员交换连接地址，可从其他成员拉取已签名的索引和已缓存的文件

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
rustsync --state .rustsync share <目录>
rustsync --state .rustsync sync <共享码>
rustsync --state .rustsync sync <共享码或配对地址> --all
rustsync --state .rustsync serve [共享码或配对地址] [--bind 0.0.0.0:48223]
rustsync --state .rustsync list
rustsync --state .rustsync get <相对路径>
rustsync --state .rustsync preview <相对路径>
rustsync --state .rustsync release <相对路径>
```

桌面端状态目录默认在系统应用数据目录，可用 `RUSTSYNC_STATE_DIR` 覆盖。

桌面端在「软件设置 → 网络与节点」修改统一监听地址、端口和设备名称。启动应用即监听，保存监听配置后立即切换。预定义主机每行填写一台对端设备的 IP 和监听端口，例如 `192.168.1.20:48222` 或 `[fd00::20]:48222`。

从「＋」创建共享文件夹时选择本地目录。需要分享时，打开该文件夹的菜单并点「分享」，再生成临时或永久共享码。临时共享码在 15 分钟内可以授权一台设备，永久共享码可以多次使用。已授权的设备也可以使用文件夹的配对地址重新连接。接收时选择存放位置，文件会以原始目录结构保存，可从 RustSync 或系统文件管理器打开。旧桌面版只保存索引和缓存，已有接收需要重新指定目录。

应用运行时会定期检查发布目录和接收目录。文件夹菜单的「强制同步」立即重新读取发布端索引并检查接收目录里的内容。每个目录的 `.RustSync` 保存同步数据库、缓存和冲突副本。接收目录默认备份远端删除的文件，可在该文件夹的设置中关闭。冲突和删除备份分别位于 `.RustSync/conflicts` 和 `.RustSync/deleted`。

CLI 的 `share` 默认生成临时共享码，传入 `--permanent` 可获取永久共享码。旧的 `id` 和 `share --allow` 仍可用于手动配对。CLI 的 `sync --all` 把文件保存到离线缓存，差分传输时可复用旧副本的内容块。首次下载、旧副本不可用或发布端运行早期 `rustsync/2` 版本时仍传输完整文件。输出的下载字节数为正文数据。

### 同一共享内的对等节点

共享码仍用于首次加入，目录由创建共享的节点维护。成员使用创建者签发的凭证，通过直连交换本共享的成员地址。下载会尝试其他成员的可用缓存，目录维护节点不可达时也能从成员取得已签名的索引版本。索引不会退回已知的旧版本。索引更新和文件下载仍可通过原来的界面和命令操作。

桌面应用运行时会监听其他成员的请求。CLI 节点运行 `serve <共享码>` 加入并常驻，或对已经加入的共享运行 `serve`。可在另一个终端用同一 `--state` 执行 `get` 或 `sync --all` 来填充本地缓存。离线可用的文件会在校验后提供给同一共享的授权成员。成员发现需要至少一个已知地址可达，连接仍使用局域网或其他可直连的网络。

共享成员通过独立的状态订阅转发签名的连接状态。第一条数据连接建立、最后一条并行连接断开时会推送变更。桌面端区分本机直连和共享内其他节点之间的连接。节点异常退出时，未续期的连接报告会在约一分钟后过期。

CLI 可以重复传入 `--host`。`share` 用它设置并输出共享的地址候选，`sync` 则用它连接并在索引拉取成功后保存。两条命令都支持 `--clear-hosts`。

```bash
rustsync --state .rustsync sync <共享码> --host 192.168.1.20 --host nas.example.com
```

## 协议与兼容

当前协议为 `rustsync/2`。共享码功能需要在两端使用支持共享码的版本。开发阶段不保证跨版本兼容。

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
