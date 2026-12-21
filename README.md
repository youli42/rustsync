# RustSync

RustSync 在 Windows、Android 和 Linux 设备之间同步文件。两台设备就能建立对等共享，无需常驻服务器。也可以让一台 Debian 主机长期在线，方便手机和电脑在不同时间同步。

> [!WARNING]
> **项目仍在开发中。** 协议、索引和存储格式可能随版本变化。请先用测试目录试用，升级前独立备份重要文件、配置和设备状态。**删除操作会同步到其他设备**，不要把同步仓库当作唯一备份。

[下载发布版](https://github.com/youli42/rustsync/releases) · [第一次同步](#第一次同步) · [命令行同步](#命令行同步) · [Debian 常驻服务](#debian-常驻服务) · [反馈问题](https://github.com/youli42/rustsync/issues)

![RustSync 暗色宽屏界面，左侧显示三台设备，中间为同步文件，右侧为视频封面和副本信息](docs/screenshots/dark-wide.png)

## 第一次同步

先在电脑和手机上[安装 RustSync](#安装与运行)，建议两端使用同一版本并连接到同一局域网。

1. **电脑创建共享。** 新建一个测试目录，放入一张图片。打开 RustSync，点击右上角 **＋ → 创建共享文件夹**，选择此目录。首次使用建议保留普通文件存储，点击 **创建文件夹**。
2. **生成共享码。** 在左侧找到刚创建的文件夹，点 **… → 分享 → 生成临时共享码**。将完整的 `RS3-` 共享码私下发送到手机。新版可读取旧码，新生成的压缩码需要接收方更新 RustSync 后才能使用。首次分享时，请保持电脑在线直到手机加入。
3. **手机加入。** 点 **＋ → 打开其他人的共享**，粘贴共享码。输入应用内文件夹名称，或点 **手机文件夹** 选择一个空目录。选择 **始终同步全部文件**，点 **添加文件夹**。
4. **验证结果。** 等手机显示“已下载”，点图片选择打开方式。再从手机的 **… → 重命名** 修改测试图片名称，确认电脑也收到新名称。点 **文件分布** 可查看各设备持有的文件和连接状态。

新版临时共享码自生成起 **15 分钟内可重复使用**。发码设备离线后，任意已升级、可连接且未暂停该仓库的成员都能授权，包括发码后才加入的成员。请确保各设备时间准确。过期后已加入的设备仍可同步。旧版临时码仍需发码设备在线，且只能授权一台设备。永久共享码长期有效。不要把共享码发到公开聊天、日志或 Issue 中。

## 选择适合的同步方式

| 需求 | 操作 |
| --- | --- |
| 希望整份目录在断网时仍可用 | 在 **仓库设置 → 同步类型** 选择 **始终同步全部文件**，等文件全部下载后再断网。 |
| 手机空间有限 | 选择 **选择性同步（按需下载）**，先同步索引，再下载需要的文件。 |
| 出门前保留指定文件 | 在文件菜单选择 **设为始终离线**，确认下载完成。自动释放闲置文件时会跳过它。 |
| 只想腾出本机空间 | 确认其他设备还有完整副本，选择 **释放本地空间**。再次下载时需要持有副本的设备在线。 |
| 刚改过文件但列表还没更新 | 在仓库菜单点击 **强制同步**，重新扫描本地目录并同步。 |

**普通文件仓库开启「始终同步全部文件」后，在资源管理器中删除已同步的本地文件也会删除其他设备上的对应版本。** 重命名文件或文件夹时，同步会保留能确认属于同一文件的历史版本。只想节省本机空间时，请使用 **释放本地空间**。首次升级或切换到始终同步时，请先等一次同步完成，再在资源管理器中删除或改名。

**文件分布** 里的在线覆盖率根据设备近期上报的清单估算。“含离线记录”达到 100% 时，仍可能有部分文件暂时无法下载。需要离线使用时，请看“本机已有”。

## 暗色模式与手机操作

在 Windows 或 Android 点右上角 **＋ → 添加文件**，选择仓库和目标目录，再选择一个或多个文件。卡片视图默认使用当前目录。同名文件会跳过，源文件不变。Android 也可在系统文件管理器或相册中选择文件，点 **分享 → RustSync**，确认保存位置后导入。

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

### 插件管理

从左侧栏的 **插件管理** 或 **软件设置 → 插件管理 → 管理插件** 进入。桌面和 Android 管理本机插件，Web 页面管理所连接服务器的插件，所有管理端共用服务器配置。插件不会随同步仓库传播。

- **全部 / 已启用 / 已停用** 可以筛选插件。新用户的内置插件默认停用。全局开关只影响继承设置的仓库。停用 WebDAV 时，对应仓库停止监听并保留账号和证书。重新启用后按保存的配置恢复，已暂停的仓库除外。选择仓库并点击“配置仓库”可以管理单个共享。Windows 桌面端和 Linux 服务端内置 WebDAV，Android 暂无此服务。内置插件可以停用，无法卸载。
- **内置应用** 包括“墨页 · 漫画阅读器”、“图片画廊”和“文档速览”。直接打开开关即可，无需安装或联网。侧栏显示当前仓库生效的应用，打开后选择仓库和视图。文档预览沿用 32 KiB 上限，图片使用现有缩略图或原件预览。停用会隐藏入口。只有从文件安装的外部插件可以卸载。
- **从文件安装** 支持单文件 JavaScript（`.js`）和 JSON 视图包（`.rsplugin` 或 `.json`），均使用 UTF-8，最大 64 KiB。SDK 3 可确认覆盖同 ID 的脚本插件，保留开关和进度。卸载 JS 插件会清除当前浏览器或设备上的该插件进度。仅安装来源可信的脚本。

- **仓库设置 → 插件** 可选择继承全局、独立启用或独立停用。开关和选项分开保存。勾选字段旁的「继承」并保存可单独恢复跟随全局。仅仓库插件默认停用。墨页支持按仓库保存排版、背景、续读、滑动翻页、格式与默认阅读目录。
- **WebDAV 共享** 在仓库插件区管理。启用插件后还需开启共享、设置监听地址并授权账号。停用全局默认不会关闭独立启用的共享。请在「管理共享」核对实际运行状态。

#### JavaScript 插件（SDK 3 与 API 2）

新版接口、权限表、分块读取和自定义组件示例见 [插件开发指南](docs/plugin-sdk.md)。[小说阅读器](examples/text-reader.js)、[音频播放器](examples/audio-player.js) 和 [媒体资源墙](examples/media-wall.js) 可直接从文件安装。

在插件管理中开启“墨页 · 漫画阅读器”。[查看内置源码](examples/ink-reader.js)。从侧栏打开，选择仓库、图片文件夹。每个文件夹是一本漫画，支持单页和双页、左右阅读方向、适宽和整页、目录、滑动和方向键。进度按插件、仓库、目录在本机记录。仅显示已有预览或可读取的图片，远程缩略图不等于原图。也可选择本机 CBZ、CBR、ZIP 或 RAR 并点击“打开漫画”。旧版墨页可在插件列表更新。

插件首行以 `// @rustsync ` 声明元数据，以下为兼容的 API 2，后续代码定义 `createPlugin(context)`，返回同步事件处理函数。下例可另存为 `first.js` 直接导入。

```js
// @rustsync {"api_version":2,"id":"example.first","name":"看图","version":"1.0","description":"点击切换图片"}
function createPlugin({files, saved}) {
  let i = files.findIndex(f => f.name === saved?.name);
  if (i < 0) i = 0;
  return event => {
    if (event.id === 'next') i = (i + 1) % files.length;
    const f = files[i];
    return {save:{name:f.name}, ui:{tag:'div', children:[
      {tag:'button', text:'下一张', action:'next'},
      {tag:'img', file:f.index, title:f.name, style:{width:'100%'}}
    ]}};
  };
}
```

- 宿主提供当前目录名 `folder`、目录内图片信息 `files`（index、name、size、modified）及上次返回的 `saved`。不传绝对路径和图片字节。换目录、退出或关闭时销毁 Worker。脚本顶层还会在安装检查时由临时 QuickJS 实例求值。
- 事件包括 `{type:'start'}`、`{type:'action',id,value}`、`{type:'key',key}` 和 `{type:'swipe',direction}`。每次返回 `{ui,save?}`。界面可组合 div、span、p、strong、h3、small、button、img、range、select。字段包括 text、title、children、action、disabled、style。range 使用 min/max/value，select 使用 options 和选项下标 value，img 使用 file 下标和可选 thumbnail。样式白名单见 `desktop-ui/js-plugin.mjs`。
- 引擎和漫画示例随应用离线发布，修改 `scripts/plugin-worker.mjs` 或示例后运行 `npm run build:ui`。脚本在独立 Worker 的 QuickJS/WASM 中运行，无法直接访问 DOM、Tauri、网络、任意路径或其他插件。宿主负责渲染和读取图片。单次运算预算 350 ms，QuickJS 堆限制 32 MiB。单屏限 450 个节点、两张原图、总计 30 张图片。单条进度最多 8192 个 JSON 字符，每插件最多保留 100 个目录、总计 131072 个字符。

#### JSON 视图插件（API 1）

可参考 [漫画翻页示例](examples/comic-reader.rsplugin)。每个包使用小写反向域名 ID，允许数字和连字符，保留 `org.rustsync.*`。提供 `api_version: 1`、`name`、`version`、`description` 和 1–8 个 `views`。每个视图用 `name` 命名，用 `extensions` 指定 1–64 个不含点的小写扩展名。布局 `layout` 可选 `gallery`（缩略图）、`list`（路径列表）、`reader`（逐页预览），排序 `sort` 可选 `path`（自然页码）、`recent`（最近修改）、`size`（从大到小）。宿主渲染全部视图，包本身不获得文件句柄或网络权限。每个宿主最多安装 64 个视图插件。

`plugin_manager` 接收 `request`，操作为 `list`、`install`（manifest）、`toggle`（plugin、enabled）、`remove`（plugin）。宿主保存 `plugins.installed` 与 `plugins.disabled`。仓库设置通过 `service_plugins` 获取启用且版本兼容的服务。服务命令示例为 `service_command` 参数 `{"id":"<仓库 ID>","plugin":"org.rustsync.webdav","change":{"action":"status"}}`。配置位于本机 `services[仓库 ID][插件 ID]`，旧 `webdav[仓库 ID]` 配置读取时迁移，下次保存写入新格式。保管好含私钥的宿主配置备份。

新内置服务在 `src/services.rs` 按平台注册 `Service<H>`，提供描述符、运行状态、配置判断、恢复、停止和命令处理。前端在 `desktop-ui/app.mjs` 的 `servicePanels` 注册配置面板。新增视图布局要同步扩展 `src/plugins.rs` 和 `desktop-ui/plugins.mjs`。API 2 的脚本通过受限界面桥扩展，不能注册原生服务。

### WebDAV 共享

Windows 桌面端和 Debian 管理页面均可在 **仓库设置 → 插件** 中独立启用 WebDAV，再到 **WebDAV 共享 → 管理共享** 开启监听。默认关闭，普通文件和分块仓库共用相同的文件视图。Debian 使用分块存储时无需挂载，转换前请备份工作目录并预留重建空间。

1. 点击“管理共享”，添加专用账号。授权目录填写仓库内已有的相对路径，例如 `项目/设计`，留空表示整个仓库。账号只能看到该路径下的内容。授权跟随路径，目录改名后请撤销旧账号并重新授权。
2. 默认只读。读写还允许新建目录、上传、覆盖、改名和移动。“读写和删除”可删除整个子树，变更会同步到其他设备。立即保存仅显示一次的随机密码，丢失后请撤销并重新创建账号。
3. 指定本机 IP 和独立端口，例如 `127.0.0.1:8443` 仅供本机使用。局域网访问时填写本机局域网地址，限制防火墙访问范围。开启共享后，复制 PEM 到客户端，核对 SHA-256 指纹并信任该证书。更改地址前先关闭共享，重新开启后重新核对证书。
4. 在客户端用显示的 HTTPS 地址和专用账号登录。例如将 PEM 保存为 `dav.pem` 后，可用下列命令列目录，密码按提示输入。

```sh
curl --cacert dav.pem --user reader -X PROPFIND -H 'Depth: 1' https://127.0.0.1:8443/
```

支持 OPTIONS、PROPFIND（深度 0 或 1）、GET、HEAD、PUT、MKCOL、MOVE 和 DELETE。支持范围读取和 ETag，编辑时建议带上 `If-Match`。MOVE 不覆盖已有目标，不提供 LOCK、COPY 或分段写入。依赖锁或使用临时文件覆盖原文件的客户端可能需要另存再上传。

写入需要本机有完整的已有版本。遇到冲突请先同步或下载文件，刷新后再编辑。普通文件删除时保留在本机 `.RustSync/backup`，分块文件进入回收站。暂停同步会停用共享，恢复同步会尝试重新监听。撤销最后一个账号会关闭共享。管理令牌、配对码和 WebDAV 密码分别使用，仓库内不会同步这些账号或证书私钥。

### SFTP 共享

在 Windows 桌面端或 Debian 管理页面打开 **仓库设置 → 插件**，启用 SFTP 并点 **管理共享**。每个仓库可配置一个监听地址、一个 Ed25519 客户端公钥和一个共享目录。默认关闭，开启后默认只读。勾选 **允许写入** 可新建目录、上传和覆盖文件。更改权限前请先关闭共享。

上传在客户端关闭文件时提交。若版本冲突或本地有未同步修改，写入会失败，请重新连接并检查文件。暂不支持删除、重命名或修改权限，使用临时文件再重命名的客户端请改用直接上传。

1. 在客户端准备 Ed25519 密钥对，将 .pub 文件中的一行公钥粘贴到设置中。客户端私钥由客户端保管。
2. 填写仓库内已有目录（如 `项目/设计`），留空共享整个仓库。授权跟随路径，目录改名或复用前请关闭共享并重新配置。
3. 设置独立监听端口并开启共享。默认 `127.0.0.1:2222` 仅限本机，跨设备访问请指定本机局域网 IP。在客户端用用户名 `rustsync` 登录，首次连接时核对界面显示的主机指纹。

```sh
sftp -i ~/.ssh/id_ed25519 -P 2222 rustsync@127.0.0.1
```

连接时读取仓库目录快照，重新连接即可刷新。下载未缓存的文件需要有可访问的在线副本。暂停同步、停用插件或关闭共享将停止服务。主机密钥保存在本机程序配置中，请妥善保护该配置文件。

## 注意事项与排查

- **移除离线设备。** 在「仓库设置 → 节点管理」展开节点详情，核对清单和独占文件数，点「移除节点」并确认。清单更新时间不代表最后在线时间。仅清理本机在该共享中缓存的连接地址和文件清单，文件、版本和其他共享不受影响。此操作不会撤销访问权限，设备重新建立经验证的连接后会再次显示。
- **同一个本地目录只交给一个运行实例管理。** 不要让桌面端、`repo` 进程和后台服务同时管理同一路径。加入共享前检查目标目录，已有文件也可能参与同步。
- **卸载 Android 应用会删除应用内目录的本机副本。** 重要文件应另存一份。后台同步可能受系统省电策略影响，排查时先将应用切回前台。
- **Windows 切换到分块存储需要重建本机仓库。** 先备份原文件，预留磁盘空间，并按提示选择独立的空挂载目录。
- **找不到设备时**，先确认双方在线、仓库未暂停、共享码有效。局域网发现使用 UDP 48224。跨网段时，在 **软件设置 → 设备与连接 → 预定义主机** 中填写对方的实际监听地址，例如 `192.168.1.20:48223`。文件同步使用 UDP，新版共享码查询预定义主机还会使用同端口的 TCP。CLI 可用 `--host 192.168.1.20:48223` 指定候选地址。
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
