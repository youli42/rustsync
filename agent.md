# RustSync 开发指南

## 项目定位
RustSync 通过 RS3 对等仓库跨设备同步文件。Windows 和 Android 共用 Rust 核心、Tauri 壳和前端。
- `src/` 管同步与存储。查版本看 `blocks.rs`、`snapshots.rs`，查改名恢复看 `rename.rs`。
- `src-tauri/` 管原生命令和平台适配，`desktop-ui/` 管界面，`tests/` 放集成与前端测试。

## 开发原则
- 开工先看分支、工作区和最近提交，保留已有改动。快速开发期允许更换协议，保留用户数据。
- 删除、覆盖或释放前复核文件内容和保留策略。遇到并发修改时保留双方，改名后再发布变更。
- FastCDC 分块，BLAKE3 校验。内容相同可复用数据块，文件身份不能只靠哈希推断。
- 回收前检查历史、快照和回收站的全部引用。恢复到共享目录的副本会参与同步。

## 构建
在项目根目录使用 PowerShell。首次运行 `npm ci`，桌面构建需要 Rust 1.92+。

用 `python scripts/test-service-features.py` 回归验证仅启用 WebDAV、仅启用 SFTP、仅启用媒体库和全部关闭四种精简构建。

核心包 `rustsync` 和桌面包 `rustsync-desktop` 默认启用 `media-library`、`webdav`、`sftp`。Windows 和 Linux 可用 `cargo build --locked -j 2 -p rustsync-desktop --no-default-features --features "media-library,webdav"` 保留媒体库和 WebDAV。按需调整列表，省略 `--features` 可关闭全部三项。精简构建时只选择目标包，避免工作区特性合并。Linux 管理端 HTTPS 独立保留。
- Windows x64：先运行 `npm run build:ui`，再运行 `cargo build --locked --release -j 2 -p rustsync-desktop`。
  单文件为 `target/release/rustsync-desktop.exe`，运行需要 WebView2。
- Android ARM64：首次运行 `rustup target add aarch64-linux-android`。本机使用以下配置，构建脚本会重建前端。

```powershell
$env:JAVA_HOME = 'D:\SSDWP\tools\jdk-21.0.12.1+1'
$env:ANDROID_HOME = 'D:\SSDWP\tools\android-sdk'
$env:NDK_HOME = Join-Path $env:ANDROID_HOME 'ndk\28.2.13676358'
$env:GRADLE_USER_HOME = 'D:\SSDWP\tools\gradle-home'
$env:Path = "$env:JAVA_HOME\bin;$env:ANDROID_HOME\platform-tools;$env:Path"
npm run android:build -- --debug
```

APK 在 `src-tauri/gen/android/app/build/outputs/apk/universal/debug/app-universal-debug.apk`。
调试 APK 默认剥离原生调试符号，Cargo 构建目录仍保留符号。需要 JNI 调试时先设置 `$env:RUSTSYNC_ANDROID_NATIVE_DEBUG = '1'`。若 Kotlin 跨盘缓存报错，检查 Gradle 回退编译结果及最终 APK 签名。

## Debian 服务与管理

- Linux x86_64 在项目根执行 `cargo build --locked --release -p rustsync --bin rustsync`，前端静态资源随程序内嵌。修改前端后先执行 `npm ci` 和 `npm run build:ui`，重新编译发布包。
- 先在可用空间大于 3 GiB 的分区上执行 `TMPDIR=$PWD/target sh scripts/debian/smoke.sh target/release/rustsync`。脚本需 openssl 和 curl，默认使用本机 38484 端口。
- 首次安装由管理员执行 `sh scripts/debian/install.sh ./rustsync <内网IPv4>`，创建专用用户以及自签名证书，启用 systemd。升级时先校验二进制文件，再原子替换 /usr/local/bin/rustsync 并重启 rustsync.service，保留 /etc/rustsync、/var/lib/rustsync 与 /srv/rustsync。
- Web 通过 HTTPS 8484 管理，校验证书后用 /etc/rustsync/token 登录。设备同步默认使用 UDP 48223。管理令牌不进入 URL、命令行参数、日志或浏览器存储。
- 管理员在服务器上用 `rustsync status`、`rustsync devices`、`rustsync transfers`、`rustsync logs` 检查服务。用 `rustsync ctl --help` 查看仓库操作。例 `rustsync ctl create photos --selective` 与 `rustsync ctl pause photos`。加入仓库用 `rustsync ctl join photos` 并从标准输入读取邀请码。服务存储限于 /srv/rustsync 和其 .disks 下各挂载盘的 rustsync 目录，支持多级相对路径。不要对服务托管目录另起独立 repo 或 sync 进程。
- src/control.rs 由 Tauri 和 Linux 服务共用。src/daemon/ 提供本机 Unix 套接字与 HTTPS，desktop-ui/web.mjs 适配浏览器。固定监听 IP 必须在对应网卡可用后方能启动，systemd 会在失败后重试。

## 测试与交付
- 用临时仓库验证断网重连、并发编辑、删除恢复和中断重启。桌面测试用 `RUSTSYNC_STATE_DIR` 隔离配置。
- 前端运行 `npm run test:ui`。Rust 运行 `cargo test --workspace --all-targets -j 2`，限制并发以降低链接内存占用。
- 提交前检查 `cargo fmt --all -- --check` 和 `cargo clippy --workspace --all-targets -j 2 -- -D warnings`。
- 测试包放在 `target/packages/`，文件名标明版本、代码提交、平台与架构。验证 EXE 独立启动和 APK 签名，注明未实测项。

### Windows 自动化测试网络规则

- 本机多设备模拟优先绑定 `127.0.0.1`，无需局域网访问时不添加防火墙规则。固定同一构建配置的 `CARGO_TARGET_DIR`。
- 需要局域网入站连接时，先用 `cargo test --no-run` 编译，再按本次构建输出的可执行文件完整路径，仅为确需联网的测试程序自动添加临时入站规则。范围限专用网络和本地子网，按需限定协议和端口。
- 使用本轮唯一的规则名称，记录成功创建的规则，在 `finally` 中清理并核验，测试失败或取消时也要执行。异常中断后仅清理能确认属于本轮的遗留规则。
- 管理规则需要管理员权限。权限不足时继续可执行的本机测试，明确报告受阻的局域网测试。不得关闭系统防火墙、修改全局通知设置或更改其他应用的授权。

## Trilium 知识库
项目目标与验收 `Z3uHq4iAE8e4` · 开源选型与许可 `ZZ61gSo1fkqY` · 开发记录 `afs0aPEXi9y7`。
开工查最新子笔记，交付时按轮次简记改动、验证和剩余问题，写后回读。项目内仅保留 `agent.md`。

## 本地参考
同级目录中，界面与索引查 `tauri`、`rusqlite`，分块查 `seafile-server`、`seafile`、`fastcdc-rs`、`BLAKE3`。
差量查 `rsync`、`fast_rsync`、`librsync`，组网查 `iroh`、`iroh-blobs`、`rust-libp2p`、`syncthing`、`EasyTier`。
移植源码前核对文件许可，尤其留意 rsync 的 GPL 和 Seafile Server 的 AGPL 条款。
