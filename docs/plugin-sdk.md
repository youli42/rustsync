# RustSync JavaScript SDK 3

## 从测试包开始

本地导入的脚本继续使用 SDK 3。内置页面使用的版本 4 仅用于随包发布的原生界面，由宿主登记固定模块、样式和文件夹菜单。外部文件无法注册此类页面或使用保留的 `org.rustsync.` 前缀。

内置页面在宿主 WebView 中运行，属于受信任的应用代码。媒体库只能通过页面接口对当前仓库执行资料读写、预览、封面导入和阅读操作。跨仓库续读请求同时携带来源仓库和个人仓库，原生端在读取前后核对两个仓库及其权限，写入时从鉴权到提交都与配置变更互斥。媒体库提供的设置入口只绑定随包的墨页。

独立阅读窗口使用单独的原生命令表。每次请求都检查窗口对应的仓库和模式，漫画模式还需启用内置墨页。脚本由原生注册表提供，页面传递的阅读上下文不包含脚本代码。权限失效会清除该窗口的上下文与漫画包授权并关闭窗口。独立墨页和文件管理继续使用主窗口的命令表。

这些页面接口用于限制内置代码的调用范围。外部脚本没有宿主 WebView 权限，只通过 QuickJS 的消息接口操作已授权内容。SDK 3 插件无法声明页面、选择原生命令或修改其他插件的开关。

Windows x64 需要 WebView2。Windows 和 Android 的「墨页 · 漫画阅读器」与「媒体库」是两个独立的内置插件，均默认停用。墨页可通过插件管理启用并独立打开。也可在媒体库的「阅读设置 → 漫画阅读」管理墨页，随后选择本机 CBZ、CBR 或在图片目录详情中选择「漫画模式」。内置阅读器沿用原有的脚本 ID 和按仓库授权，源码见 examples/ink-reader.js。其他示例可通过「从文件安装」导入。

Web 管理端仍从插件管理启用墨页。未下载的压缩包、音频和文本要先下载原件。Web 管理端的“本机”指服务器，插件安装与开关由各管理端共享，进度在当前浏览器保存。

将测试包 samples 中的两本小书放入测试仓库，两本都应只列出三张截图页，忽略文本条目。

## 单文件插件

UTF-8，最多 64 KiB。首行声明唯一 ID、API、版本、权限和 1–32 个小写扩展名。每个脚本只能声明一种权限。以下示例首行必须保持在一行内。

```js
// @rustsync {"api_version":3,"id":"demo.byte-count","name":"字节统计","version":"1.0","description":"逐块读取 TXT 并统计换行符。","access":"file","extensions":["txt"]}
function createPlugin(context, sdk) {
  let lines = 0;
  const Count = sdk.define('Count', ({text}) => sdk.h('strong', {text}));
  return event => {
    if (event.type === 'data') {
      for (const b of event.data) if (b === 10) lines++;
      if (event.eof) return {ui: Count({text: '换行符数量 ' + lines})};
    }
    return {ui: Count({text:'正在读取'}), read: sdk.read(0, event.next || 0)};
  };
}
```

| access | 宿主提供的内容 | 示例 |
| --- | --- | --- |
| comic | 目录图片或 CBZ、CBR、ZIP、RAR 内的图片清单，按编号显示原图和缩略图，不能读取原始字节 | ink-reader.js |
| file | 用户明确打开的单个文件，可按偏移读到末尾 | text-reader.js |
| archive | ZIP、CBZ、EPUB、RAR、CBR 的安全文件条目，可按编号分块读取解压内容 | 上例改为 archive 和对应扩展名即可统计首条目 |
| media | 用户选择的音视频，由宿主原生控件播放和跳转，不返回字节或播放地址 | audio-player.js |
| gallery | 匹配扩展名的目录预览，可复用宿主支持的封面和波形 | media-wall.js |

## 事件、组件和数据

- createPlugin(context, sdk) 返回同步处理函数。context 包含 access、folder、files 和 saved。files 含 index、name、size 和可选 modified。排序后仍用原始 index。打开文件、切换目录会创建新实例。
- 处理 start、action（id、value）、key（key）、swipe（direction）或 data，返回 {ui, save?, read?}。每帧至多一个读取请求。读取结果通过下一次 data 事件交付，有 index、offset、next、data、eof。读取失败会结束当前实例并显示错误。用 next 继续，在 eof 停止。避免读取中发起其他操作，新的界面会废弃旧请求。
- sdk.read(index, offset=0, length=65536) 返回请求描述，data 为字节数组。sdk.readText(index, offset=0, length=32768) 使用 UTF-8，自动避开块尾不完整的字符，建议 length 至少 4。偏移和长度均按字节计算，上限 65536。不要将整个大文件累积到脚本内存。
- sdk.h(tag, props, children) 构建节点。sdk.define(name, render) 注册实例内的组件并返回构造函数，sdk.use(name, props, children) 可按名称调用。render 接收 props 和 children。只允许 div、span、p、strong、h3、small、button、img、range、select 和受权限控制的 media。使用 text、title、style、action、disabled 等属性，img 传 file 和 thumbnail，range 传 min、max、value，select 传 options 和 value。sdk.media() 使用单个原生播放器，格式取决于系统解码器。宿主支持 mp3、wav、flac、ogg、opus、m4a、aac、mp4、m4v、webm。
- save 仅存 JSON，按插件、仓库和目录或文件分开，单条 8192 字符，最多 100 条、合计 131072 字符。切勿保存敏感正文。卸载清除当前客户端的插件进度。

## 边界与限制

QuickJS/WASM 在独立 Worker 中执行，安装检查也会运行顶层代码。没有 DOM、网络、原生命令、绝对路径和文件写入接口。只安装可信脚本。宿主在执行打开操作时检查插件、仓库和扩展名。文件句柄和随机令牌留在宿主，播放请求按 Range 分段，每次最多 1 MiB。关闭页面或换文件时请求释放，停用、更新、卸载插件和暂停、移除仓库时撤销相应授权。最多同时打开 12 个资源，闲置 30 分钟后再访问需重新打开。

压缩包只在内存中读取，不写出条目。包和可读条目解压总量各限 2 GiB，单条目 64 MiB，最多 4096 项。支持常见 ZIP 存储和 Deflate、单卷 RAR4/5。加密、分卷、ZIP64、部分固实 RAR 及新压缩算法不支持。高分辨率图片和固实包可能耗时较长。

单次脚本执行预算 350 ms，QuickJS 堆 32 MiB，返回 JSON 最多 262144 字符，界面最多 450 节点、16 层深度、30 张图片和 2 张原图。自定义组件只能组合白名单节点，不能插入 HTML、任意 CSS 或外部地址。

## 开发验证

修改 scripts/plugin-worker.mjs 或 examples/ink-reader.js 后执行 npm run build:ui，再运行 npm run test:ui 和 cargo test --locked -p rustsync --test plugin_io。修改内置墨页后还需重新编译 Rust 宿主。修改外部 JS 示例后直接重新导入即可。

## 作用域与设置

在首行元数据加入以下字段。scope 可取 global（仅全局）、repository（仅仓库，初始关闭）或 both（默认，允许覆盖）。旧包省略两项仍可加载。更改作用域需重新安装。

```json
{
  "scope": "both",
  "settings": {
    "rtl": {"kind":"switch","label":"右起","default":false},
    "size": {"kind":"range","label":"字号","min":12,"max":48,"default":18},
    "theme": {"kind":"select","label":"主题","choices":["浅色","深色"],"default":"浅色"}
  }
}
```

在 createPlugin({settings, files, saved}, sdk) 读取 settings.rtl 等值。每次启动按声明默认值、全局保存值、当前仓库保存值逐字段合并，切换仓库会重新创建 Worker。启用状态与选项分别保存。升级时按新声明保留同名且合法的值，删除或类型不兼容的字段回退到上层值。更改语义请使用新键名。卸载清除配置。

每包最多 32 项。switch 使用布尔值，number 和 range 使用整数（默认范围 0–100），text 为最多 1024 字节的字符串，color 为 #RRGGBB。select 和 radio 以单选列表呈现，multi 使用字符串数组，choices 最多 128 项。file、directory 仅在仓库表单中选择索引相对路径，空字符串表示自动选择，路径本身不授予读取权。comic 权限的 formats 数组可筛选小写扩展名和“图片目录”，directory 可指定首选分组。

设置存储在客户端或服务器的偏好文件中，普通字段只适合非敏感内容。不要存放密码、密钥或令牌。WebDAV 凭据留在原生服务面板。声明式设置不执行外部表单脚本。
