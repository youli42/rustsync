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
若 Kotlin 跨盘缓存报错，检查 Gradle 回退编译结果及最终 APK 签名。

## 测试与交付
- 用临时仓库验证断网重连、并发编辑、删除恢复和中断重启。桌面测试用 `RUSTSYNC_STATE_DIR` 隔离配置。
- 前端运行 `npm run test:ui`。Rust 运行 `cargo test --workspace --all-targets -j 2`，限制并发以降低链接内存占用。
- 提交前检查 `cargo fmt --all -- --check` 和 `cargo clippy --workspace --all-targets -j 2 -- -D warnings`。
- 测试包放在 `target/packages/`，文件名标明版本、代码提交、平台与架构。验证 EXE 独立启动和 APK 签名，注明未实测项。

## Trilium 知识库
项目目标与验收 `Z3uHq4iAE8e4` · 开源选型与许可 `ZZ61gSo1fkqY` · 开发记录 `afs0aPEXi9y7`。
开工查最新子笔记，交付时按轮次简记改动、验证和剩余问题，写后回读。项目内仅保留 `agent.md`。

## 本地参考
同级目录中，界面与索引查 `tauri`、`rusqlite`，分块查 `seafile-server`、`seafile`、`fastcdc-rs`、`BLAKE3`。
差量查 `rsync`、`fast_rsync`、`librsync`，组网查 `iroh`、`iroh-blobs`、`rust-libp2p`、`syncthing`、`EasyTier`。
移植源码前核对文件许可，尤其留意 rsync 的 GPL 和 Seafile Server 的 AGPL 条款。
