# 辞零面版 · 插件开发包

这是给插件开发者的完整开发包，包含三部分：

```
cezero-panel-devkit/
├── release/                  面板本体（干净版，双击即可运行）
│   └── cezero-panel.exe
├── plugin-sdk/               插件 SDK 源码（ABI + 可编译的示例插件）
│   ├── crates/cezero-plugin-abi/
│   └── examples/plugin-demo/
└── demo-package/
    └── demo-0.1.0.zip        示例插件的安装包（可直接装进面板）
```

---

## 快速开始（5 分钟）

### 1. 跑起来面板

双击 `release/cezero-panel.exe`。

首次启动会引导你设置管理员账号，然后浏览器打开面板。
默认地址 `http://127.0.0.1:3666`。

### 2. 装示例插件看看效果

面板 → 插件页 → 右上角「＋ 安装插件」→ 选择 `demo-package/demo-0.1.0.zip`。

确认框里能看到插件信息，点确定即可。启用后会出现「开发示例」插件，
里面 19 个动作涵盖了 SDK 的全部能力。

### 3. 编译你自己的插件

```bash
cd plugin-sdk
cargo build --release
```

产物：`target/release/cezero_plugin_demo.dll`

把 DLL 改名、配上 `plugin.toml` 和可选的 `ui/index.html`，
放进面板的 `plugins/<你的插件id>/` 目录，重启面板即可。

---

## 插件目录结构

面板启动时扫描 `plugins/` 下每个子文件夹：

```
plugins/
└── myplugin/                 ← 文件夹名必须等于 plugin.toml 里的 id
    ├── plugin.toml            ← 清单（必需）
    ├── myplugin.dll           ← 实际实现（必需，文件名在清单里指定）
    └── ui/
        └── index.html         ← 自定义界面（可选）
```

**重要**：文件夹名必须与 `id` 完全一致，否则面板会跳过并报错。
`id` 只允许小写字母和数字，且必须以字母开头（不能有 `-` `_`）。

---

## plugin.toml 最小示例

```toml
id = "myplugin"
name = "我的插件"
name_en = "My Plugin"
description = "一句话说明这个插件做什么"
version = "0.1.0"
api_version = "1"
author = "你的名字"
entry = "myplugin.dll"

# 健康检查方式：none / process / port / http
health = "none"

[[actions]]
id = "hello"
label = "打个招呼"
kind = "custom"
```

字段说明：

| 字段 | 必需 | 说明 |
|---|---|---|
| `id` | 是 | 唯一标识，小写字母+数字，字母开头 |
| `name` | 是 | 中文显示名 |
| `name_en` | 否 | 英文名 |
| `description` | 否 | 插件说明 |
| `version` | 是 | 语义化版本，如 `1.2.3` |
| `api_version` | 是 | 插件接口版本，当前为 `"1"` |
| `author` | 否 | 作者 |
| `entry` | 是 | DLL 文件名 |
| `health` | 否 | 健康检查方式，默认 `none` |

动作的 `kind` 取值：

- `custom` — 自定义动作，调用 DLL 的 `action(id)`
- `start` / `stop` / `restart` / `reload` — 生命周期动作

---

## DLL 必须导出的符号

只需要一个：

```rust
#[no_mangle]
pub extern "C" fn cezero_plugin_entry() -> *const PluginVtable
```

返回一个静态的 `PluginVtable`，里面是各回调的函数指针。

```rust
use cezero_plugin_abi::{HostApi, Outcome, PluginVtable, Status, Str, ABI_VERSION};

static mut VTABLE: PluginVtable = PluginVtable { /* ... */ };

#[no_mangle]
pub extern "C" fn cezero_plugin_entry() -> *const PluginVtable {
    // SAFETY: 只写一次，之后只读
    unsafe { &raw const VTABLE }
}
```

---

## 返回值约定

所有回调都返回 `Outcome`：

```rust
Outcome::ok()                    // 成功，无提示
Outcome::ok_msg("配置已保存")     // 成功，带自定义提示 ← 推荐
Outcome::err(Code::NotFound, "文件不存在")  // 失败，带原因
```

**`ok_msg` 里的文字会直接显示在面板的提示条里**，
所以写清楚一点，用户会看到「配置已保存」而不是笼统的「动作已执行」。

常用 `Code`：

| 值 | 含义 |
|---|---|
| `Ok` | 成功 |
| `Unsupported` | 不支持该操作 |
| `InvalidArg` | 参数非法 |
| `Internal` | 内部错误 |
| `NotFound` | 文件 / 资源不存在 |
| `Denied` | 权限不足 |
| `NotInitialized` | 插件未初始化 |
| `AlreadyRunning` | 服务已在运行 |
| `NotRunning` | 服务未运行 |

---

## 宿主提供的能力（HostApi）

插件通过 `init` 拿到的 `HostApi` 调用宿主能力。全部是 C 函数指针，
所以插件不需要链接宿主的任何库。

### 日志

```rust
(host.log)(ctx, level, Str::from("启动完成"));
```

### 读取设置

用户在面板里改的设置通过这里读：

```rust
let mut buf = [0u8; 512];
let n = (host.get_setting)(ctx, Str::from("greeting"), &mut buf);
let greeting = std::str::from_utf8(&buf[..n]).unwrap_or("");
```

### 文件 / 目录选择（异步）

**选择不再是阻塞调用**：发起后立刻返回请求 ID，结果通过回调异步送回。

`
ust
// 1. 发起，立刻拿到 ID（超时秒数由你决定）
let id = begin_pick_file("选择文件", "文本文件|*.txt|所有|*.*", 60);

// 2. 结果通过回调送回
unsafe extern "C" fn on_dialog_result(request_id: u64, result: i32, path: Str) {
    match DialogResult::from_i32(result) {
        Some(DialogResult::Picked)    => { /* path 有效 */ }
        Some(DialogResult::Cancelled) => { /* 用户取消 */ }
        Some(DialogResult::Timeout)   => { /* 到点了 */ }
        None => {}
    }
}
`

底层签名：

`
ust
(host.pick_file)(ctx, title, filter, timeout_secs) -> u64
(host.pick_dir)(ctx, title, timeout_secs) -> u64
(host.save_file)(ctx, title, default_name, filter, timeout_secs) -> u64
`

- 返回 **0** 表示发起失败（面板没打开）
- 返回非 0 只代表已受理，**不代表用户选了什么**
- 请求 ID 是**随机**的，宿主按「插件 ID + 请求 ID」精准回传

**自动续期**：到 50% 时若用户还在浏览，宿主会自动再延长一个完整周期，
所以用户慢慢挑不会被打断。

**插件也要自己做超时判断**：不要完全依赖宿主。示例插件定 60 秒，
超时后把请求从自己表里摘掉，之后再收到回调就直接忽略。

选择器是面板自己画的，直接按路径访问磁盘，**不会把文件上传到浏览器**。

### 状态码（`Code`）

所有动作都返回**状态码 + 可选消息**。状态码是规范，前端据此决定怎么展示。

| 码 | 名称 | 含义 | 前端表现 |
|---|---|---|---|
| `0` | `Ok` | 成功 | 绿色 |
| `-1` | `NotInitialized` | 插件未初始化 | 红色 |
| `-2` | `AlreadyRunning` | 服务已在运行 | 红色 |
| `-3` | `NotRunning` | 服务未运行 | 红色 |
| `-4` | `Unsupported` | 不支持该操作 | 红色 |
| `-5` | `InvalidArg` | 参数非法 | 红色 |
| `-6` | `Internal` | 内部错误 | 红色 |
| `-7` | `NotFound` | 文件 / 资源不存在 | 红色 |
| `-8` | `Denied` | 权限不足 | 红色 |
| `-9` | `Cancelled` | 用户主动取消 | **黄色** |

```rust
Outcome::ok()                                     // 0，不弹任何多余文案
Outcome::ok_msg("已导入 3 个文件")                  // 0，带消息
Outcome::err(Code::NotFound, "文件不存在")          // -7
Outcome::err_owned(Code::Cancelled, "已取消".into()) // -9，黄色
```

**消息可以留空**：`Outcome::ok()` 不带消息时，宿主不会编造「动作已执行」，
前端直接按状态码显示「成功」。要说什么由你决定。

**发起异步操作时只返回状态码**：

```rust
Outcome::ok()   // 别写「已发起选择，选好后会通知」
```

结果通过 `on_dialog_result` 回调送回，那时候再给提示。

### 回调里给用户弹提示

`on_dialog_result` 返回的 `Outcome` 会显示成**右下角弹窗**：

```rust
unsafe extern "C" fn on_dialog_result(id: u64, result: i32, path: Str) -> Outcome {
    match DialogResult::from_i32(result) {
        Some(DialogResult::Picked)    => Outcome::ok_owned(format!("已导入 {path}")),
        Some(DialogResult::Cancelled) => Outcome::err_owned(Code::Cancelled, "已取消".into()),
        Some(DialogResult::Timeout)   => Outcome::err_owned(Code::Internal, "超时".into()),
        None => Outcome::ok(),   // 不弹窗
    }
}
```

返回 `Outcome::ok()` 就不弹窗 —— 不想打扰用户时用它。

### 专属存储（沙箱）

每个插件有自己的目录 `config/plugins/<插件id>/`，读写都被限制在里面。
示例插件封装好了这些函数，可以直接抄：

```rust
// 拿目录（绝对路径）
if let Some(dir) = storage_dir() { log("info", &dir); }

// 写文件（name 只能是文件名，不能带路径）
write_file("cache.json", data.as_bytes());

// 读文件
if let Some(text) = read_file("cache.json") { /* ... */ }

// 其它
remove_file("old.tmp");
let size = file_size("cache.json");   // 不存在返回 u64::MAX
```

路径会做安全检查：绝对路径、`..`、盘符、UNC 一律拒绝。

### 其它

| 回调 | 作用 |
|---|---|
| `pick_dir` | 选目录 |
| `save_file` | 选保存位置 |
| `remove_file` | 删沙箱内文件 |
| `file_size` | 查沙箱内文件大小 |
| `data_dir` | 面板数据目录 |
| `plugin_dir` | 当前插件目录 |
| `log` | 写日志（debug/info/warn/error） |

完整的函数签名请直接看 `crates/cezero-plugin-abi/src/lib.rs` 里的 `HostApi` 定义，
每个字段都有注释说明参数和返回值。

---

## 自定义界面（可选）

如果插件需要自己的页面，放 `ui/index.html`。面板会在插件详情页
嵌入它，通过 iframe 加载。

界面里可以调用面板 API（同源，自动带登录态）：

```js
const plugins = await fetch('/api/plugins').then(r => r.json());
```

示例插件的 `ui/index.html` 演示了完整的页面风格和 API 调用。

---

## 调试

### 看日志

面板 → 日志页，筛选来源 `plugin:<你的插件id>`。
插件的 `log` 调用、初始化失败原因都会出现在这里。

### 常见问题

| 现象 | 原因 |
|---|---|
| 插件不出现在列表 | 文件夹名 ≠ `id`，或 `plugin.toml` 格式错误 |
| 启用了但动作报「插件未加载」 | DLL 加载失败，看日志里的具体原因 |
| 提示「兼容性风险」 | `api_version` 与宿主不一致，功能可能异常 |
| 动作返回「未知动作」 | 清单里没声明这个动作，或 DLL 里没实现 |

### 接口版本

当前 `api_version = "1"`。如果宿主升级了接口，你仍能用旧版本运行，
但面板会提示兼容性风险。建议跟进更新。

---

## 打包分发

把这三样压成 zip：

```
myplugin/
├── plugin.toml
├── myplugin.dll
└── ui/index.html
```

注意：

- 顶层可以套一层目录（如 `myplugin/`），面板会自动识别
- 面板会找**最浅层**的 `plugin.toml` 作为包根
- 包内不要有 `__MACOSX` 之类的垃圾目录

用户通过面板「＋ 安装插件」选择这个 zip 即可安装。
面板会显示插件名、版本、作者、说明，以及和已装版本的升降级关系。

---

## 版本升级

改 `plugin.toml` 里的 `version`，重新编译打包。
用户安装时面板会识别为 `upgrade` 或 `downgrade` 并提示。

---

## 许可

SDK 与示例代码为 MIT 许可，可自由用于商业项目。
