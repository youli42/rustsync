# RustSync

RustSync 是一款支持 Windows、Android 和 Linux 的**分布式文件同步工具**。所有节点地位平等，两台设备就能直接同步，无需中心服务器。

- **创建共享的设备可以离线。** 同一仓库的其他在线设备仍能互相同步。只要有可连接的设备持有文件副本，就能从它下载原件。
- **常在线节点按需添加。** 例如，手机先把照片同步到家里的 Debian 主机。等电脑开机后，即使手机已离线，电脑也能从主机下载照片。主机和手机、电脑一样，都是普通节点。

[下载发布版](https://github.com/youli42/rustsync/releases) · [反馈问题](https://github.com/youli42/rustsync/issues) · [插件开发](docs/plugin-sdk.md)

本文对应 **master 开发版**。首次使用建议先用测试目录，两端安装相同版本。

> [!WARNING]
> **删除前先确认同步模式。** 全量同步会把普通文件仓内经完整扫描和目录身份核实的文件、文件夹删除同步到所有设备，不允许释放本机副本。按需同步下，文件管理器删除只影响本机。要共享删除，请在 RustSync 内多选文件或文件夹，确认范围后选择“在所有设备中删除”。重要文件请另行备份。

![RustSync 文件列表、预览和设备副本信息](docs/screenshots/dark-wide.png)

## 安装与启动

| 平台 | 启动方式 |
| --- | --- |
| Windows x64 | 使用安装包，或将便携 ZIP 解压到可写目录后运行 `Start-Portable.cmd`。需要 WebView2。 |
| Android ARM64 | 安装签名 APK。支持从系统相册或文件管理器分享文件到 RustSync。 |
| Linux x86_64 | 解压便携包，运行 `./rustsync web` 打开本机管理界面，或用 `./rustsync --help` 查看命令行用法。 |
| Debian amd64 | 安装 `.deb`。首次配置常驻服务时运行 `sudo rustsync-setup 192.168.1.20`，将示例 IP 换成服务器的内网地址。 |

Linux 便携 Web 默认在本机免密访问 `https://127.0.0.1:8484`，请勿公开此入口。局域网访问用 `./rustsync web --lan`，按提示设置密码并核对证书指纹。Debian 服务使用 `https://服务器内网IP:8484`，核对证书后用 `/etc/rustsync/token` 登录。

## 第一次同步

1. **电脑创建共享。** 在测试目录放一张图片，点 **＋ → 创建共享文件夹**，选择该目录，保留普通文件存储，点 **创建文件夹**。
2. **邀请手机。** 在文件夹菜单点 **… → 分享 → 生成临时共享码**，私下发送完整的 `RS4-` 共享码。临时码在 15 分钟内可重复使用，首次加入时保持电脑在线。
3. **手机加入。** 点 **＋ → 打开其他人的共享**，粘贴共享码，选择空目录或填写应用内文件夹名称，选择 **始终同步全部文件**，点 **添加文件夹**。
4. **验证双向同步。** 等手机显示“已下载”，在手机上重命名图片，确认电脑上的文件名也随之更新。

共享码过期不影响已加入的设备。当前开发版已停用旧版仓库码，请两端升级后重新生成。若设备无法互相发现，可在 **预定义主机** 中填写对方的 IP 和监听端口。文件同步使用 UDP，共享码可通过同端口的 TCP 查询成员。

## 按需下载与离线使用

- **始终同步全部文件** 适合整份目录离线使用。断网前在 **文件分布** 中查看“本机已有”，预览图不能证明原件已下载。
- **选择性同步（按需下载）** 先同步索引，需要时再下载原件。常用文件可 **设为始终离线**。重新下载时，至少要有一台持有原件的设备在线。

## 备份与升级

退出 RustSync 后完整备份仓库，包括隐藏的 `.RustSync` 目录。普通文件被外部程序覆盖后，如果所有设备都丢失了旧内容，仅凭历史记录无法恢复。

开发版可以继续读取 v0.1.8 的独立块。首次以读写方式打开会迁移路径设置并登记块库格式。请一起保留 `.RustSync/blocks/`、`.RustSync/block-packs-v1/` 和索引数据库。**迁移后不要用旧程序打开同一个目录。** 如需回退，请恢复完整的升级前备份。更早将块正文存入 SQLite 的仓库仍需先用原程序导出文件、历史、快照和回收站内容。

## 分块仓库巡检

在测试副本中将下列路径换成实际仓库根目录，不要填隐藏的 `.RustSync` 目录。

```sh
rustsync audit ./repository
rustsync audit ./repository --repair-from ./trusted-copy
rustsync --state ./device audit ./repository --repair-peers
```

第一条只读，输出问题块、影响版本数和整库校验结果。修复选项互斥。第二条只读访问可信副本，按块校验并修复。第三条需要现有设备配置和已配对仓库，只请求当前共享文件，不从其他成员索取私有历史。缺少来源或尚有损坏时应保留报告和原件，检查 `repair.issues`、`repair.remaining` 与 `integrity`。修复不能重建不存在的历史清单。

开发阶段的兼容范围和基准命令见[版本记录](docs/releases/v0.1.11.md)。

## 从源码构建

安装 Rust、Node.js 和 npm。桌面端需要 Rust 1.92 及以上。先在项目根目录运行 `npm ci` 和 `npm run build:ui`，再按平台构建。

| 目标 | 命令 |
| --- | --- |
| Windows 桌面端 | `cargo build --locked --release -j 2 -p rustsync-desktop` |
| Linux CLI 和 Web | `cargo build --locked --release -p rustsync --bin rustsync` |
| Android ARM64 | 配置 JDK、Android SDK、NDK 和 Rust 目标 `aarch64-linux-android` 后运行 `npm run android:build` |
