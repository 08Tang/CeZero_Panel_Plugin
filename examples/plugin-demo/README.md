# 辞零面版插件开发示例

一个可直接编译运行的插件示例，演示插件系统的完整能力。

演示的内容：

- **内联注入界面**：4 个页面（概览 / 动作 / 存储 / 指南），不套 iframe
- **多页面标签栏**：`[[ui.pages]]` 声明多个页面，面板自动生成切换
- **插件自建控制按钮**：面板不再渲染 `actions` 按钮栏
- **异步弹窗**：`show_dialog`，点外部不关闭
- **异步文件选择**：`pick_file` / `pick_dir` / `save_file`
- **存储沙箱**：只能读写 `config/plugins/demo/`
- **设置读写**：`get_setting` / `set_setting`
- **自绘下拉菜单**：页面上的 `<select>` 自动美化

## 快速开始

```bash
# 1. 编译插件（在仓库根目录）
cargo build -p cezero-plugin-demo --release
```

产物按平台不同：

| 平台 | 产物 | 放入插件目录后 |
|---|---|---|
| Windows | `target/release/cezero_plugin_demo.dll` | `plugins/demo/demo.dll` |
| Linux | `target/release/libcezero_plugin_demo.so` | `plugins/demo/libdemo.so` |
| macOS | `target/release/libcezero_plugin_demo.dylib` | `plugins/demo/libdemo.dylib` |

```bash
# 2. 准备插件目录
mkdir -p plugins/demo/ui

# 3. 拷贝产物
# Windows:
cp target/release/cezero_plugin_demo.dll plugins/demo/demo.dll
# Linux:
cp target/release/libcezero_plugin_demo.so plugins/demo/libdemo.so

# 4. 拷贝清单与界面（四个页面都要）
cp examples/plugin-demo/plugin.toml plugins/demo/plugin.toml
cp examples/plugin-demo/ui/*.html plugins/demo/ui/

# 5. 启动面板，在「插件」页启用「开发示例」
```

启用后左侧菜单会出现「开发示例」。点进去有四个标签页：

| 页面 | 内容 |
|---|---|
| 概览 | 运行状态、服务控制按钮、快捷演示 |
| 动作演示 | 同步动作、异步弹窗、文件选择、下拉菜单 |
| 存储与设置 | 沙箱路径、配置文件读写、设置项当前值 |
| 开发指南 | 内联页面 / 弹窗 / 动作的写法说明 |

> **CI 会自动构建双平台插件**：Windows job 产出 `demo.dll`，
> Linux job 产出 `libdemo.so`，两者都会随面板产物一起打包到
> `examples/demo/` 目录，解压后可直接参考。

## 目录结构

```
examples/plugin-demo/
  Cargo.toml        # crate-type = ["cdylib"] —— 关键
  src/lib.rs        # 插件实现，导出 cezero_plugin_entry
  plugin.toml       # 插件清单
  ui/
    overview.html   # 概览：状态 + 服务控制 + 快捷演示
    actions.html    # 动作演示：同步动作、弹窗、文件选择
    storage.html    # 存储与设置：沙箱、配置读写
    guide.html      # 开发指南：写法说明
```

插件安装到面板后的样子：

```
plugins/demo/
  plugin.toml       # 清单
  demo.dll          # 动态库（Windows）
  ui/
    overview.html
    actions.html
    storage.html
    guide.html
```

> 页面文件名、数量都不固定，`plugin.toml` 的 `[[ui.pages]]` 怎么写就怎么加载。

## 清单格式

```toml
id = "demo"                    # 唯一 ID，必须与目录名一致
name = "开发示例"
version = "0.3.0"
api_version = "2"              # ABI 兼容版本

[lib]
file = "demo"                  # 只写名字时自动补平台前后缀
entry = "cezero_plugin_entry"  # 入口函数名
auto_start = false             # 启用时是否自动 start()

# 界面：inline 内联注入面板 DOM（推荐）；frame 套 iframe（旧方式）
[ui]
mode = "inline"

# 多个页面 → 面板自动生成标签栏
[[ui.pages]]
id = "overview"
title = "概览"
file = "ui/overview.html"

[[ui.pages]]
id = "actions"
title = "动作演示"
file = "ui/actions.html"

[[menu]]
id = "demo"
title = "开发示例"

[[actions]]
id = "start"
title = "启动"
kind = "start"                 # start/stop/restart/reload 走 DLL 对应入口

[[actions]]
id = "hello"
title = "打个招呼"
kind = "custom"                # custom 走 DLL 的 action("hello")

[[settings]]
key = "name"
label = "你的名字"
kind = "text"
default = "世界"
```

> **面板不再渲染 `actions` 按钮栏**。按钮由插件页面自己画
> （`<button class="btn">`），面板只负责转发动作调用。
> 只有 `ui.mode = "form"`（没有自定义页面）的插件才退回内置渲染。

`[lib] file` 的平台补齐规则：

| 写法 | Windows | Linux | macOS |
|---|---|---|---|
| `file = "demo"` | `demo.dll` | `libdemo.so` | `libdemo.dylib` |
| `file = "demo.dll"` | `demo.dll` | `demo.dll` | `demo.dll` |

需要为不同平台提供不同库时，可用
`file_windows` / `file_linux` / `file_macos` 单独指定。

## ABI 约定

宿主与插件之间只使用**纯 C ABI**，定义在 `crates/cezero-plugin-abi`。

### 入口函数

```rust
#[no_mangle]
pub extern "C" fn cezero_plugin_entry() -> *const PluginVtable {
    &VTABLE as *const _
}
```

返回一张静态的函数表。宿主加载 DLL 后第一个调用它，并校验
`abi_version` 是否等于宿主的 `ABI_VERSION`。

### 函数表

```rust
pub struct PluginVtable {
    pub id: Str,
    pub version: Str,
    pub abi_version: u32,
    pub capabilities: u32,

    pub init:     Option<unsafe extern "C" fn(*const HostApi) -> Outcome>,
    pub start:    Option<unsafe extern "C" fn() -> Outcome>,
    pub stop:     Option<unsafe extern "C" fn() -> Outcome>,
    pub restart:  Option<unsafe extern "C" fn() -> Outcome>,
    pub reload:   Option<unsafe extern "C" fn() -> Outcome>,
    pub status:   Option<unsafe extern "C" fn() -> Status>,
    pub action:   Option<unsafe extern "C" fn(Str) -> Outcome>,
    pub shutdown: Option<unsafe extern "C" fn()>,
}
```

所有函数指针都可以是 `None`，表示不支持该操作（宿主会提示「不支持」）。

### 调用顺序

```
LoadLibrary / dlopen
  → cezero_plugin_entry()      取 vtable，校验 ABI 版本
  → init(&HostApi)             初始化
  → start()                    （可选，auto_start 或用户点击）
  → status() / action() ...    运行期间按需调用
  → stop()                     停用前
  → shutdown()                 释放资源
FreeLibrary / dlclose
```

## 异步选择文件（ABI 2）

**ABI 2 起，选择文件 / 目录 / 保存不再是阻塞调用。**

### 旧方式（ABI 1，已废弃）

`
ust
// 宿主一直卡着，直到用户选完才返回
let path = pick_file("选择文件", "*.*");   // 可能卡几分钟
`

问题：插件动作整个被卡住，而且插件无法区分「用户还在挑」和「已经放弃了」。

### 新方式（ABI 2）

`
ust
// 1. 发起请求，立刻拿到 ID，不阻塞
let id = begin_pick_file("选择文件", "文本文件|*.txt|所有|*.*", 60);
//                                                                  ↑ 超时秒数，由插件决定

// 2. 结果通过回调异步送回，按 ID 找自己的请求
unsafe extern "C" fn on_dialog_result(request_id: u64, result: i32, path: Str) {
    match DialogResult::from_i32(result) {
        Some(DialogResult::Picked)    => { /* path 有效 */ }
        Some(DialogResult::Cancelled) => { /* 用户取消 */ }
        Some(DialogResult::Timeout)   => { /* 到点了，没人选 */ }
        None => { /* 未知值 */ }
    }
}
`

### 三种结果

| DialogResult | 含义 | path |
|---|---|---|
| Picked | 用户选定了路径 | 有效 |
| Cancelled | 用户主动取消 | 空 |
| Timeout | 插件指定的时长已到 | 空 |

### 请求 ID 是随机的

ID 由宿主用 UUID 生成（非自增），宿主保存
ID → (插件 ID, 截止时间)。回传时按**插件 ID + 请求 ID**
精准找到发起方，不会串到别的插件上。

插件拿到 ID 后自己记在表里，回调时按 ID 查回自己的上下文：

`
ust
struct PendingPick {
    started: Instant,
    label: &'static str,
}
static PENDING: Mutex<Vec<(u64, PendingPick)>> = Mutex::new(Vec::new());
`

### 超时由插件决定，宿主还会自动续期

	imeout_secs 由插件传入（传 0 用宿主默认 600 秒）。

**自动续期**：如果到了 50% 时用户还在浏览（前端一直在轮询、
选取器还开着），宿主会自动把截止时间再延长一个完整周期。
所以用户慢慢挑不会被打断，而真正没人管的时候又能及时清理。

续期有上限（最多 8 次），避免「开着选取器不动」导致请求永不清理。

### 插件也该有自己的超时判断

不要完全依赖宿主。示例插件自己定 60 秒：

`
ust
const PICK_TIMEOUT_SECS: u32 = 60;

fn sweep_timeouts() -> Vec<(&'static str, u64)> { /* 超时的从表里摘掉 */ }
`

超时后把请求从自己的表里删掉，**之后再收到宿主的回调就直接忽略**。
这样插件和宿主的节奏互不依赖。

### 回调的注意事项

1. **可能从任意线程调用** —— 插件里要自己加锁
2. **不要做耗时操作** —— 会拖住宿主
3. **必须实现 on_dialog_result** —— 不实现的话永远收不到结果

## 状态码（`Code`）

插件所有动作都通过 `Outcome` 返回**状态码 + 可选消息**。
状态码是规范，前端据此决定怎么展示；消息只是补充说明。

```rust
Outcome::ok()                                    // 0，成功，无消息
Outcome::ok_msg("已导入 3 个文件")                 // 0，成功，带消息
Outcome::err(Code::NotFound, "文件不存在")         // -7，失败
Outcome::err_owned(Code::Denied, format!("{e}")) // 运行时构造的消息
```

### 完整状态码表

| 码 | 名称 | 含义 | 前端表现 |
|---|---|---|---|
| `0` | `Ok` | 成功 | 绿色提示 |
| `-1` | `NotInitialized` | 插件未初始化 | 红色错误 |
| `-2` | `AlreadyRunning` | 服务已在运行 | 红色错误 |
| `-3` | `NotRunning` | 服务未运行 | 红色错误 |
| `-4` | `Unsupported` | 插件不支持该操作 | 红色错误 |
| `-5` | `InvalidArg` | 参数非法 | 红色错误 |
| `-6` | `Internal` | 插件内部错误 | 红色错误 |
| `-7` | `NotFound` | 文件 / 资源不存在 | 红色错误 |
| `-8` | `Denied` | 权限不足 / 路径被拒绝 | 红色错误 |
| `-9` | `Cancelled` | 操作被用户取消 | **黄色警告** |

`Cancelled` 是特意和错误区分开的：用户点了取消不是故障，
不该用红色错误去吓人。

### 消息可以留空

`Outcome::ok()` 不带消息。宿主**不会**替你编一句「动作已执行」，
前端直接按状态码显示「成功」。这样更规范 —— 要说什么由插件决定。

### 发起选择时只返回状态码

发起文件选择这类**异步**操作时，动作本身只表示「请求已受理」：

```rust
Outcome::ok()   // 就这一句，不要写「已发起选择，选好后会通知」
```

真正的结果通过 `on_dialog_result` 回调送回，那时候再给用户提示。

## 异步弹窗（`show_dialog`）

比文件选择更通用：让用户在几个按钮里选一个。

```rust
let show = host.show_dialog?;
let id = unsafe {
    show(
        host.ctx,
        Str::new("卸载 Nginx"),              // 标题
        Str::new("将删除 runtime/ 目录。"),   // 正文，\n 换行
        Str::new("取消|卸载"),                // 按钮，| 分隔
        300,                                 // 超时秒数
    )
};
```

和 `pick_file` 完全一样的套路：

1. 立即返回请求 ID（0 表示发起失败）
2. 用户点完按钮，宿主调 `on_dialog_result(request_id, result, path)`
3. `result == Picked` 时，**`path` 是被点击按钮的序号**（"0" / "1" …）

### 约定：最后一个按钮是确认

```rust
// 按钮 "取消|卸载" → 0 = 取消，1 = 卸载
if path.trim() != "1" {
    return Outcome::err(Code::Cancelled, "已取消");
}
do_uninstall()
```

把「确认」放最后有两个好处：符合大多数 UI 习惯，而且
「按钮数 - 1」永远指向主要操作。

### 点外部不会关闭

这是**刻意的**：弹窗往往出现在一个正在进行的操作里（比如重装会覆盖
配置），用户误点外部就关掉会让人不知道操作到底执行了没有。

所以弹窗只能通过按钮离开。Esc 视为取消。

### 和面板弹窗的区别

插件页面里还能用面板自己的弹窗，不走 ABI：

```js
// 插件页面（JS）：面板的弹窗
const ok = await host.confirm({
  title: '确认',
  body: '要继续吗？',
  confirmText: '继续',
  tone: 'warn',        // info | warn | danger
});
if (ok !== 0) return;  // 0 = 确认
```

| | `show_dialog`（ABI） | `host.confirm`（页面） |
|---|---|---|
| 谁发起 | 插件 Rust 代码 | 插件页面 JS |
| 结果怎么回 | `on_dialog_result` 回调 | `await` 直接拿返回值 |
| 适用 | 动作执行中需要确认 | 页面上的交互 |

## 回调里给用户弹提示

`on_dialog_result` 返回的 `Outcome` 会被宿主显示成**右下角弹窗**：

```rust
unsafe extern "C" fn on_dialog_result(request_id: u64, result: i32, path: Str) -> Outcome {
    match DialogResult::from_i32(result) {
        Some(DialogResult::Picked) => {
            // 干活……
            Outcome::ok_owned(format!("已导入 {path}"))
        }
        Some(DialogResult::Cancelled) => {
            // 取消用 Cancelled 码，显示成黄色而不是红色
            Outcome::err_owned(Code::Cancelled, "已取消选择".into())
        }
        Some(DialogResult::Timeout) => {
            Outcome::err_owned(Code::Internal, "选择超时，请重新操作".into())
        }
        None => Outcome::ok(),   // 未知结果：不弹窗
    }
}
```

**返回 `Outcome::ok()` 就不弹窗** —— 不想打扰用户时用它。

## 五条硬性约束

### 1. 不能跨边界传 Rust 容器

```rust
// ❌ 错误：宿主和插件各自用不同的分配器，释放时必然崩溃
#[no_mangle]
pub extern "C" fn get_name() -> String { ... }

// ✅ 正确：用指针 + 长度的视图
Str::from_static("demo")
```

### 2. 返回的字符串必须 `'static`

```rust
// ❌ 错误：函数返回后内存已失效
let s = format!("第 {n} 次");
Outcome { message: Str::new(&s) }

// ✅ 正确：用静态字符串
Outcome::ok_msg("已启动")
```

需要动态文案时，先写日志（日志回调会立刻拷贝），返回静态提示：

```rust
log("info", &format!("累计启动 {n} 次"));
Outcome::ok_msg("统计已输出")
```

### 3. 状态放全局变量

宿主可能在不同时间点调用各个函数，局部变量无法跨调用保持。

```rust
static STATE: DemoState = DemoState::new();
```

### 4. 清理逻辑写在 `shutdown`

DLL 卸载时 Rust 的全局变量析构**不保证执行**，不要在 `Drop` 里做事。

### 5. 不要依赖 `cezero-core`

插件只依赖 `cezero-plugin-abi`。依赖 `cezero-core` 会把整个宿主代码
打进插件，既臃肿又容易与宿主版本冲突。

## 常见问题

**Q：启用插件时报「动态库不存在」？**

检查 `plugin.toml` 的 `[lib] file` 与实际文件名是否一致。
注意平台前缀：Linux 下 `file = "demo"` 会找 `libdemo.so`。

**Q：报「动态库未导出符号 cezero_plugin_entry」？**

确认：
- 入口函数有 `#[no_mangle]`
- 是 `pub extern "C" fn`
- `Cargo.toml` 里有 `crate-type = ["cdylib"]`

**Q：报「ABI 版本不匹配」？**

插件编译时用的 `cezero-plugin-abi` 版本与宿主不一致。
用同一份仓库重新编译插件即可。

**Q：插件里能开线程 / 监听端口吗？**

可以。但要注意：
- 在 `start()` 里启动，在 `stop()` / `shutdown()` 里确保线程退出
- 不要在 `DllMain`（Rust 里是库初始化）阶段做复杂操作
- 插件崩溃会带崩整个面板，建议用 `catch_unwind` 兜住 panic

**Q：能不能不用 Rust 写插件？**

可以。ABI 是纯 C 的，C/C++/Zig/Go（cgo）都能实现，
只要导出 `cezero_plugin_entry` 并返回结构一致的 vtable 即可。
