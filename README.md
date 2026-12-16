# RustSync

RustSync 在 Windows、Android 和 Linux 设备之间同步文件。两台设备就能建立对等共享，无需常驻服务器。也可以让一台 Debian 主机长期在线，方便手机和电脑在不同时间同步。

> [!WARNING]
> **项目仍在开发中。** 协议、索引和存储格式可能随版本变化。请先用测试目录试用，升级前独立备份重要文件、配置和设备状态。**删除操作会同步到其他设备**，不要把同步仓库当作唯一备份。

[下载发布版](https://github.com/youli42/rustsync/releases) · [第一次同步](#第一次同步) · [命令行同步](#命令行同步) · [Debian 常驻服务](#debian-常驻服务) · [反馈问题](https://github.com/youli42/rustsync/issues)

![RustSync 暗色宽屏界面，左侧显示三台设备，中间为同步文件，右侧为视频封面和副本信息](docs/screenshots/dark-wide.png)

## 第一次同步

先在电脑和手机上[安装 RustSync](#安装与运行)，建议两端使用同一版本并连接到同一局域网。

1. **电脑创建共享。** 新建一个测试目录，放入一张图片。打开 RustSync，点击右上角 **＋ → 创建共享文件夹**，选择此目录。首次使用建议保留普通文件存储，点击 **创建文件夹**。
2. **生成共享码。** 在左侧找到刚创建的文件夹，点 **… → 分享 → 生成临时共享码**。将完整的 `RS3-` 共享码私下发送到手机，保持电脑在线。
3. **手机加入。** 点 **＋ → 打开其他人的共享**，粘贴共享码。输入应用内文件夹名称，或点 **手机文件夹** 选择一个空目录。选择 **始终同步全部文件**，点 **添加文件夹**。
4. **验证结果。** 等手机显示“已下载”，点图片选择打开方式。再从手机的 **… → 重命名** 修改测试图片名称，确认电脑也收到新名称。点 **文件分布** 可查看各设备持有的文件和连接状态。

临时共享码在 **15 分钟内可授权一台设备**，需要发码设备在线。永久共享码可重复授权设备，请像保管密码一样保管它。不要把共享码发到公开聊天、日志或 Issue 中。

## 选择适合的同步方式

| 需求 | 操作 |
| --- | --- |
| 希望整份目录在断网时仍可用 | 在 **仓库设置 → 同步类型** 选择 **始终同步全部文件**，等文件全部下载后再断网。 |
| 手机空间有限 | 选择 **选择性同步（按需下载）**，先同步索引，再下载需要的文件。 |
| 出门前保留指定文件 | 在文件菜单选择 **设为始终离线**，确认下载完成。自动释放闲置文件时会跳过它。 |
| 只想腾出本机空间 | 确认其他设备还有完整副本，选择 **释放本地空间**。再次下载时需要持有副本的设备在线。 |
| 刚改过文件但列表还没更新 | 在仓库菜单点击 **强制同步**，重新扫描本地目录并同步。 |

**文件分布** 里的在线覆盖率根据设备近期上报的清单估算。“含离线记录”达到 100% 时，仍可能有部分文件暂时无法下载。需要离线使用时，请看“本机已有”。

## 暗色模式与手机操作

在 **软件设置 → 外观 → 主题** 中选择 **跟随系统**、**亮色** 或 **暗色**。跟随系统时，电脑和手机各自响应本机的主题变化。

<p align="center">
  <img src="docs/screenshots/dark-grid.png" width="36%" alt="安卓暗色网格视图，展示视频封面、图片和音频波形">
  <img src="docs/screenshots/dark-summary.png" width="36%" alt="安卓暗色文件分布页，展示本机和在线设备的文件覆盖率">
</p>

手机上点左上角打开仓库侧栏，点文件旁的 **…** 查看操作。系统返回键会逐层关闭明细、弹窗、侧栏或设置，回到根页面后再返回会将应用切到后台。屏幕变宽时，界面自动切换为双栏或三栏。

以上截图来自 Android 实机，宽屏图使用同一台设备模拟大屏。示例仓库有 8 个文件，由手机、Windows 和 Debian 三端共享。

## 安装与运行

在 [Releases](https://github.com/youli42/rustsync/releases) 选择适合设备的文件。本文介绍当前主分支，已发布版本的界面和功能可能略有差异。

| 平台 | 下载与启动 |
| --- | --- |
| Windows x64 | 选择安装包或便携 ZIP。便携 ZIP 解压到可写目录后运行 `Start-Portable.cmd`。图形界面需要 WebView2。 |
| Android ARM64 | 安装签名 APK。若旧调试版与正式版签名不同，请先备份应用内文件，再处理安装冲突。 |
| Linux x86_64 | 解压便携包，运行 `./rustsync --help`。Debian amd64 也可使用发布页提供的 `.deb` 包。 |

### 命令行同步

下面使用 Linux 便携包，假设两台设备都已在各自解压目录打开终端。Windows 可将 `./rustsync` 换成实际的 CLI 可执行文件路径。始终使用同一个本机状态目录，并将它放在共享目录之外。

**设备 A** 创建仓库并持续同步。终端会输出共享码，保持进程运行。

```sh
mkdir -p "$HOME/RustSyncDemo"
echo hello > "$HOME/RustSyncDemo/hello.txt"
./rustsync --state "$HOME/.rustsync" repo "$HOME/RustSyncDemo"
```

**设备 B** 准备空目录，运行下列命令，按提示粘贴设备 A 的共享码并回车。

```sh
mkdir -p "$HOME/RustSyncDemo"
./rustsync --state "$HOME/.rustsync" repo "$HOME/RustSyncDemo" --join
```

按 `Ctrl+C` 停止持续同步。再次启动时使用设备 A 的 `repo` 命令即可，已加入的设备无需再次输入共享码。若只想手动同步，在该设备停止 `repo` 后执行以下命令。

```sh
./rustsync --state "$HOME/.rustsync" sync "$HOME/RustSyncDemo"
./rustsync --state "$HOME/.rustsync" list "$HOME/RustSyncDemo"
```

只刷新索引可给 `sync` 加上 `--index-only`，这次操作不会发布本地修改或下载文件。需要指定文件时，可运行 `./rustsync --state "$HOME/.rustsync" get "$HOME/RustSyncDemo" hello.txt`。

### Linux 便携 Web

将 Linux 可执行文件放入当前用户可写的独立目录，运行 `./rustsync web`，在同一台机器打开 `https://127.0.0.1:8484`，无需输入密码。Web 默认只监听回环地址，同步端口为 `0.0.0.0:48223`。按 Ctrl+C 停止。无需安装服务或 OpenSSL。

- 需要其他设备访问时运行 `./rustsync web --lan`。首次启动在服务器终端设置并确认至少 12 个字符的管理密码，再通过启动时显示的 HTTPS 地址登录。此选项监听所有 IPv4 接口，请限制在可信网络。浏览器刷新后需重新登录。
- 本机免密限直接访问 127.0.0.1 或 localhost。本机其他用户和程序也能管理服务，请勿在不可信的多用户主机上使用或通过反向代理公开本机入口。首次访问时请将浏览器中的证书 SHA-256 指纹与终端输出核对，服务器地址变化时证书会重新生成。
- 可用 `--port 9443` 指定 Web 端口，或用 `--data /path/to/private-dir` 指定整个便携目录。默认目录是可执行文件旁的 `portable/`，其中 `config/` 保存证书、私钥和密码校验值，`data/` 保存设备身份和状态，`files/` 存放同步文件。请使用支持 Unix 权限和套接字的文件系统，目录权限为 0700。备份整个目录，勿将其作为共享目录。
- 忘记密码时，停服后将 `portable/config/password` 移到安全位置，重新运行 `./rustsync web --lan` 设置密码。若要从本机命令行管理，使用 `./rustsync ctl --socket ./portable/control.sock list`（在程序目录执行）。

### Debian 常驻服务

首次安装 `.deb` 后，如需后台运行，执行 `sudo rustsync-setup 192.168.1.20`，把示例 IP 换成服务器已有的内网地址。已有服务升级时保留 `/etc/rustsync`、`/var/lib/rustsync` 和 `/srv/rustsync`，不要重复初始化。

```sh
sudo rustsync status
sudo rustsync ctl create photos
sudo rustsync ctl invite photos
sudo rustsync ctl sync photos
sudo rustsync devices
```

在初始设置下，上面的 `create` 命令会创建独立仓库 `/srv/rustsync/photos`。要让服务器加入已有共享，改用 `sudo rustsync ctl join photos` 并从标准输入提供共享码，跳过创建和发码步骤。

#### Web 后台管理多盘

登录后打开顶栏的「存储管理」。初始存储根目录为 `/srv/rustsync`。后台读取服务所在挂载命名空间的 `/proc/self/mountinfo`，只列出存储根目录和 `.disks` 下直接挂载的数据盘。服务不会分区、格式化或挂载裸设备。

例如，要接入一块名为 `archive` 的数据盘，先创建挂载点 `/srv/rustsync/.disks/archive`，由管理员将已有文件系统挂载到这里并配置开机挂载。确认挂载成功后，在盘内为服务准备独立目录。

```sh
disk=/srv/rustsync/.disks/archive
sudo mountpoint -q "$disk" && sudo install -d -o rustsync -g rustsync -m 0700 "$disk/rustsync"
```

- 重新打开「存储管理」查看容量和剩余空间。选择默认盘和盘内目录，留空使用盘内存储根目录。CLI 的 `ctl create`、`ctl join` 同样使用默认位置。
- 创建或加入共享时，点「浏览」选择服务器目录，也可以输入相对路径，如 `images/2026`。默认从配置的存储位置开始，手动选盘从该盘根目录开始。「新建文件夹」会立即创建并进入目录，取消选择时保留新目录。禁止路径穿越、符号链接、隐藏目录、嵌套共享和跨挂载点。遇到同名共享时 CLI 请用完整仓库 ID。
- 每盘默认预留 3 GiB。服务在同步前检查空间，阈值统一设置，按盘判断。请保留每盘的 `.rustsync-volume` 身份文件。卸载前先暂停共享，重新挂载后重启服务。默认盘离线时不会自动换盘。
- 迁移前暂停共享并停止其他写入。在「存储管理」点「选择迁移位置」，选择父目录并填写尚不存在的目标目录名。复制校验通过后切换位置，保留原始目录。检查内容后手动恢复同步，确认无误后再处理原副本。
- 当前开发版更新了服务配置格式。已有旧版仓库或待加入记录的服务器，升级前请备份服务状态及文件，并在旧版中先停止这些共享。

管理页面位于 `https://<服务器内网IP>:8484/`。先核验自签名证书，再用服务器上 `/etc/rustsync/token` 中的管理令牌登录。仅向受信任的网络开放管理端口。

## 注意事项与排查

- **移除离线设备。** 展开侧栏共享的设备列表，点离线设备旁的「移除」并确认。仅清理本机在该共享中缓存的连接地址和文件清单，文件、版本和其他共享不受影响。此操作不会撤销访问权限，设备重新建立经验证的连接后会再次显示。
- **同一个本地目录只交给一个运行实例管理。** 不要让桌面端、`repo` 进程和后台服务同时管理同一路径。加入共享前检查目标目录，已有文件也可能参与同步。
- **卸载 Android 应用会删除应用内目录的本机副本。** 重要文件应另存一份。后台同步可能受系统省电策略影响，排查时先将应用切回前台。
- **Windows 切换到分块存储需要重建本机仓库。** 先备份原文件，预留磁盘空间，并按提示选择独立的空挂载目录。
- **找不到设备时**，先确认双方在线、仓库未暂停、共享码有效。局域网发现使用 UDP 48224。跨网段时，在 **软件设置 → 设备与连接 → 预定义主机** 中填写对方的实际监听地址，例如 `192.168.1.20:48223`。文件同步使用 UDP，永久码查询成员还会使用同端口的 TCP。CLI 可用 `--host 192.168.1.20:48223` 指定候选地址。
- **看到预览不代表已下载原件。** 释放空间或让其他设备下线前，请确认需要的原件已经下载。

## 从源码构建

安装 Rust 工具链、Node.js 和 npm。桌面端要求 Rust 1.92 或更高版本。先构建前端，Linux 服务也会内嵌这些静态资源。

```sh
npm ci
npm run build:ui
cargo build --locked --release -p rustsync --bin rustsync
```

在 Windows 上运行 `cargo build --locked --release -j 2 -p rustsync-desktop` 构建桌面端。Android 构建还需要 JDK、Android SDK、NDK 和 `aarch64-linux-android` Rust 目标，配置完成后运行 `npm run android:build`。分发前需签名并验证 APK。

前端测试用 `npm run test:ui`，Rust 测试用 `cargo test --workspace --all-targets -j 2`。反馈问题时请附上版本、平台、同步模式和复现步骤，并隐去共享码、管理令牌与私人文件路径。
