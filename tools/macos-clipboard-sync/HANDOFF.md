# 交接：CyIME 剪贴板同步 macOS 端

给接手的人（或 Mac 上的 Hana）看的现状说明。目标、验证状态、已知坑、下一步都在这里。

## 一分钟上手

位置：CyIME 仓库根下的 `tools/macos-clipboard-sync/`。纯 Rust，没有外部服务、没有配置中心。

```sh
# 协议层测试：任何平台都能跑（不需要 macOS）
cargo test --lib --test protocol

# 在 Mac 上跑（需要 Xcode 命令行工具：xcode-select --install）
cargo run --release

# 打成可双击的 .app（临时签名）
./bundle.sh              # 当前架构
./bundle.sh universal    # 通用二进制
```

运行后菜单栏出现剪贴板图标，无 Dock 图标。首次双击 .app 若被 Gatekeeper 拦，
去「系统设置 › 隐私与安全性」点「仍要打开」。

v2 路径为 Mac 菜单栏「启用加密同步（v2）」→「显示配对二维码…」，再用安卓 CyIME 的「扫码连接」扫描。旧版可分别启停，兼容原有插件。

## macOS 集成状态

2026-12-11，在 Apple Silicon / macOS 26.6 完成桌面集成。

- v2 在 `18742` 独立监听，可在菜单里启停、扫码、暂停任一方向和解除配对。
- TLS 设备身份与配对记录分别保存在 `v2-identity.json` 与 `v2-devices.json`。现有配置缺少 v2 字段时按默认值加载。
- Core Image 渲染二维码。Bonjour 广播 `_cyime-clip._tcp`，剪贴板变化触发主动 TLS 推送。
- 116 项测试通过，含 75 个库单测、23 个 v1 集成、16 个 v2 集成、2 个 macOS 原生测试。覆盖二维码回读、真实系统剪贴板与模拟手机双向传输、失败写入可重试、重启后身份与配对保留、撤销后旧令牌失效。
- 已在本机启动签名后的 0.2.0，确认 TLS 端口 `18742`、重启前后证书指纹一致，以及 Bonjour 可解析端口和 TXT 字段 `v`、`id`、`kind`、`name`、`fp`。

**待验收**：从菜单实际打开二维码弹窗，用安卓 CyIME 真机扫码，检查「附近电脑」、双向收发、方向开关和解除配对。

## v1 真机验收记录与复测步骤

按这个顺序，每条都要真机看到结果，不要只看测试绿。

### 1. 配对码不会被同步出去

菜单里点「配对码」复制 → 用手机 CyIME 触发一次拉取（打开键盘即可）→
手机剪贴板**不应**变成那串配对码。

这条对应一个曾经真实存在的缺陷：`write_secret` 写完把明文存进缓存，
但剪贴板上其实是带 `org.nspasteboard.ConcealedType` 的内容，缓存和真实状态不一致，
下一次 GET 就把配对码发出去了。现在写入后一律以剪贴板真实内容重建缓存。

顺带确认配对码本身**粘得出来**——如果 macOS 不接受给自定义类型写空字符串，
现在的实现会判定写入失败并把剪贴板撤空，表现为"点了复制但什么都没有"。
代码里用 `has_concealed_marker()` 回查真实类型来判断，不信任 `setString` 的返回值。

### 2. 别的应用刚复制的内容不会被覆盖

先让服务端开始处理推送，再在请求体读完前从另一应用复制文字 A。
期望：这次 PUT 收到 409，电脑剪贴板仍是 A。本机验收通过等待 HTTP `100 Continue`
后再复制来控制时序。

409 的判定点在 `src/clipboard.rs` 的 `write_if_unchanged`：查版本、去重、写入、
回读确认全在同一次调用里，中间不插任何读。

### 3. 关掉「允许手机读取」不会拖累另一个方向

菜单里取消勾选「允许手机读取本机剪贴板」→ 手机端「测试电脑连接」应当**通过**
（GET 回 204），手机 → 电脑的推送仍正常。

这条是为了绕开客户端的一个行为：它把 403 当错误并进入共享退避，
而退避会同时挡住另一个方向。详见下面「设计取舍」。

### 4. 退出与改端口能立刻重绑

改端口 → 端口立刻生效；退出 App → 再启动能重新监听同一端口。

底层是 tiny_http：`stop()` 唤醒并等待请求线程，然后通知独立的 accept 线程关闭监听。
重绑时会短暂等待旧监听关闭。若某条连接发了一半请求体就卡住，`join()` 会等（tiny_http 没给读超时），
表现为退出时菜单短暂无响应。只接自己的手机时碰不到，但值得确认一次。

## 三轮校核已经修掉的问题（不用重走）

接手时如果发现某处写法看着多余，多半是为了修下面某一条：

| 症状 | 根因 | 现在的做法 |
| --- | --- | --- |
| 配对码被同步给手机 | 写入后缓存记的是明文，剪贴板其实是 concealed | 写入后一律 `store_from()` 以真实内容重建缓存 |
| 别的应用刚复制的内容被覆盖 | 只比缓存里的版本号，缓存不知道外部变化 | `write_if_unchanged` 里主动向系统重查 `changeCount` |
| 已观测到冲突仍覆盖 | 读快照失败时把版本号前进到了新版本，被当成新基线 | `CacheView::reject()` 不前进版本号（`src/cache.rs`，有单测） |
| 回 200 但内容没写进去 | 写入后不回读，`setString` 失败也算成功 | 回读确认，不一致回 503 |
| 写失败把剪贴板清空 | `clearContents()` 后写入失败 | 失败时尝试恢复原内容；撤明文只用 `changeCount` 判定归属，不比文本 |
| 关一个方向卡死另一个方向 | 403 触发客户端共享退避，pending 项永久占位 | 去掉 `receive_enabled`；禁用读取时回 204 而不是 403 |
| 手机反复重试同一条 | 只由 Unicode 空白组成的文本被发出去，宿主 `isNotBlank()` 拒掉 | 空白按 Kotlin 定义判定 |
| 配对码存得下但手机发不出 | 长度按字数算，客户端按字节算 | `is_valid_code` 用 `code.len()` |
| 表面开着其实不通 | `for …incoming_requests()` 遇错静默退出，菜单仍显示"已开启" | `recv_timeout` 循环 + `listener_down` 显示在菜单第一行 |

## 设计取舍（有理由的，别顺手改回去）

**只有一个方向开关。** v1 协议里没有"方向"概念，客户端把 403 当错误。若用 403 关掉
「手机 → 电脑」，客户端待推送的那条会一直占位、把后续 pull 也挡住，永久卡死
（`ClipboardSyncSession.pump` 里 push 失败直接 `return`）。所以那一方向做成永远可用；
关掉「电脑 → 手机」用 204 表态，客户端语义就是"没有可同步内容"。要做真正的单向，
得等 v2 的状态接口。

**刻意不用 403。** 客户端对 403 的处理是"方向被禁"并进入共享退避，连带拖累另一方向。

**明文 HTTP。** v1 就是明文 + Basic 认证，配对码不提供传输加密。这是明确的取舍，
只用于可信局域网。v2 才上 TLS 固定证书 + Bearer + mDNS + 推送。

**只在 `changeCount` 变了才读剪贴板。** macOS 15 起，程序主动读剪贴板会触发
「某应用粘贴自某应用」的系统提示。缓存序号后，手机每 2 秒轮询但只有真复制时才读内容。

**响应体按编码后长度再卡一次。** 64 KiB 是原始 UTF-8 字节，但 JSON 转义会膨胀
（控制字符是 `\u00XX`，六字节一个），64 KiB 的控制字符转义后约 393 KiB，
超过客户端 `readProfile` 的 256 KiB 上限。`body_fits()` 负责这一层。

**空白跟 Kotlin 的定义，不是 Java 的。** 客户端是 `remote.text.isNotBlank()`，
Kotlin 的 `Char.isWhitespace()` 是 `Character.isWhitespace(c) || Character.isSpaceChar(c)`，
两个方法的并集。和 Rust 的 `char::is_whitespace()` 双向都有差集：
`U+001C`–`U+001F` 在 Kotlin 算空白、`U+0085` 不算。弄错不是漏发就是误拒。

## 代码地图

```
src/lib.rs             协议层入口（平台无关）
src/config.rs          配置读写、配对码生成与校验（长度按 UTF-8 字节）
src/profile.rs         v1 profile 组装与校验、ETag、响应体上限、宿主空白定义
src/cache.rs           剪贴板缓存视图状态机：读失败不前进版本号（关键不变式，有单测）
src/clipboard_types.rs 类型过滤规则（concealed / transient / 文件）
src/server.rs          HTTP 服务端、Basic 认证、状态码、WriteOutcome
src/net.rs             本机局域网 IPv4、时间文案
src/main.rs            程序入口（macOS 分支 + 非 macOS 的提示分支）
src/clipboard.rs       NSPasteboard 后端：读缓存、敏感过滤、写后回读确认
src/menu.rs            状态栏图标、菜单、弹窗
tests/protocol.rs      真实 HTTP 集成测试（内存剪贴板，不碰系统剪贴板）
bundle.sh              打 .app（Info.plist 里 LSUIElement=true）
```

`clipboard_types.rs`、`cache.rs`、`profile.rs`、`config.rs`、`server.rs` 都在 lib 里，
所以能在 Linux 上真实测。**越往上（clipboard.rs / menu.rs）越只能靠类型检查**——
接手时优先把新逻辑往 lib 里放，别往这两个文件里堆。

## v2：加密扫码协议

协议层可独立测试，`src/macos_v2.rs` 负责 macOS 监听生命周期、二维码、Bonjour 和主动推送。

```
src/v2/mod.rs        路由：/api/pair、/api/status、/api/clipboard、/api/peer
src/v2/clock.rs      stamp 排序（对应手机端 ClipboardClock）
src/v2/pairing.rs    二维码内容、配对请求/应答、令牌
src/v2/http.rs       极简 HTTP/1.1（服务端与客户端两侧，支持 keep-alive）
src/v2/tls.rs        自签证书 + 指纹固定（服务端与客户端都固定）
src/v2/listener.rs   TLS 监听：握手 → keep-alive 循环 → route
src/v2/push.rs       向手机推送（按手指纹固定），重试 0/30s/2m/10m
src/v2/storage.rs    证书、设备 ID 与配对持久化
tests/v2_protocol.rs 16 个端到端用例：真 TLS + 真 HTTP
```

与 v1 的三处关键差异，不要按 v1 的直觉改：

- **403 + `sync_paused` 是正常信号。** 客户端收到它会把该方向暂停，不会报错重试。
  所以 v2 可以真正做方向开关（v1 不行）。
- **`POST /api/peer` 的 origin 必须从连接的远端 IP 推出来。** 手机只报 `port`、
  `fingerprint`、`token`，地址由服务端拼（与手机端 `WindowsPairingProtocol.registration`
  的 `remoteHost` 一致）。让手机自报地址等于让它自选转发目标。
- **序号（`stamp`）比 v1 多了排序职责。** 本机复制用复制时间（抬到不小于已知最大值，
  防同毫秒撞车和系统时间回拨）；收到别人的沿用对方序号且不再转发，否则多设备会来回弹。

已测到：二维码能生成并被手机端规则接受、配对发放 43 字符令牌、错误密钥/过期窗口/
重复配对、status 字段、ETag 304、204、PUT 回显与去重、旧内容不覆盖、peer 注册后
`push_pin`/`push_port` 正确、暂停方向回 403+`sync_paused` 且另一方向仍可用、
证书指纹不符时握手失败、keep-alive 复用、同端口连续重绑、真推到假手机。

## 跨平台开发的一个坑

引入 rustls + rcgen 后它们带 C 代码（ring）。在 Linux 上
`cargo check --target aarch64-apple-darwin` 会因为缺 macOS SDK 失败。本机有一个 zig 包装可用：

```sh
CC_aarch64_apple_darwin=$PWD/scripts/cc-darwin.sh cargo check --target aarch64-apple-darwin --all-targets
```

`scripts/cc-darwin.sh` 只用于 Linux 侧交叉检查，**不要**在 macOS 上设置这个环境变量。

## 下一步

用安卓真机扫码并复制测试文本，按上面的待验收项复测。Windows 服务端是独立项目。

## 踩过的坑（省时间）

- **LuaJ 的数字是 double**，但 `LuaDouble.valueOf` 会把整数值装成 `LuaInteger`，
  所以 `size` 序列化出来是 `38` 而不是 `38.0`。仍然写成了"整数浮点也接受"，因为
  安卓端 JSON 是 Lua 和 Kotlin 两处拼的。
- **不要用 `char::is_whitespace()` 对齐 Kotlin**，见上面「设计取舍」。
- **测试桩别把"系统真实状态"和"缓存视图"混成一个字段**。混在一起时，409 用例只断言了
  状态码，等于没验证"别人的内容真被保住了"。现在 `MemoryClipboard` 分 `text/system`
  和 `cache_text/cached` 两套。
- **测试要能识别实现失效**。改完先做一次变异：把修复点改回去，确认对应测试会红。
  这个仓库现在有三处做过这个验证（`poll_generation` → `generation`、
  `CacheView::reject` 前进版本、删掉 `read_limited` 的体积检查）。
- **`tiny_http` 的 `for …incoming_requests()` 会静默结束**：`next()` 是 `recv().ok()`，
  任何内部错误都让迭代终止，线程退出、端口不再响应，而界面毫无察觉。用 `recv_timeout` 循环。

## 校核

这个模块经过三轮独立校核（一个只读、专门挑"会在真机上失败"的问题的 agent）。
每轮都找出了真问题，都不是风格意见。

在 Mac 上重新派校核时，把这些交给它：
- 本文件
- 契约来源：`plugins/cyime-windows-sync/main.lua`、
  `plugin-core/src/main/java/com/kingzcheung/xime/plugin/core/sync/ClipboardSyncSession.kt`、
  `.../api/ClipboardSyncPlugin.kt`、`.../lua/LuaClipboardSyncPluginAdapter.kt`
- 约束：手机端零改动；明文 HTTP 是已接受取舍
- 明确告诉它"哪部分没在真机验证过"，否则它会把推断当成事实

有用的提问方式：「找会导致真机失败或数据错误的问题」，而不是「review 一下代码」。
