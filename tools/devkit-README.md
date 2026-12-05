# 辞零面版 · 插件开发包

这是给插件开发者的完整开发包，包含三部分：

```
cezero-panel-devkit/
├── release/                  面板本体（干净版，双击即可运行）
│   └── cezero-panel.exe
├── plugin-sdk/               插件 SDK 源码（ABI + 可编译的示例插件）
│   ├── Cargo.toml            工作区清单
│   ├── crates/cezero-plugin-abi/
│   ├── examples/plugin-demo/
│   └── plugins/nginx/        Nginx 插件完整源码
└── demo-package/
    └── demo-3.11.2.zip       示例插件的安装包（可直接装进面板）
```

---

## 快速开始（5 分钟）

### 1. 跑起来面板

双击 `release/cezero-panel.exe`。

首次启动会引导你设置管理员账号，然后浏览器打开面板。
默认地址 `http://127.0.0.1:3666`。

### 2. 装示例插件看看效果

面板 → 插件页 → 右上角「＋ 安装插件」→ 选择 `demo-package/demo-3.11.2.zip`。

启用后左侧菜单出现「开发示例」，点进去有四个页面：

| 页面 | 看什么 |
|---|---|
| 概览 | 运行状态、服务控制按钮、快捷演示 |
| 动作演示 | 同步动作、异步弹窗、文件选择、下拉菜单 |
| 存储与设置 | 沙箱路径、配置文件读写、设置项当前值 |
| 开发指南 | 内联页面 / 弹窗 / 动作的写法 |

### 3. 编译自己的插件

```bash
cd plugin-sdk

# 编译示例（产物在 target/release/）
cargo build -p cezero-plugin-demo --release

# 编译 Nginx 插件
cargo build -p cezero-plugin-nginx --release
```

Windows 产物是 `cezero_plugin_demo.dll`，改名为 `demo.dll` 后
连同 `plugin.toml` 和 `ui/` 一起放进面板的 `plugins/demo/` 目录。

---

## 插件长什么样

最小可用的插件目录：

```
plugins/myplugin/
  plugin.toml        # 清单：id、名字、动作、页面
  myplugin.dll       # 动态库，导出 cezero_plugin_entry
  ui/
    overview.html    # 自定义界面（可选）
```

`plugin.toml` 最小示例：

```toml
id = "myplugin"
name = "我的插件"
version = "0.1.0"
api_version = "2"

[lib]
file = "myplugin"

[ui]
mode = "inline"

[[ui.pages]]
id = "overview"
title = "概览"
file = "ui/overview.html"

[[actions]]
id = "start"
title = "启动"
kind = "start"
```

---

## 界面怎么画

面板把插件页面的 HTML **内联注入**到自己的 DOM（不套 iframe），
所以字体、间距、滚动条、主题变量天然一致。

写页面时：

- **不要写** `<html>` / `<head>` / `<body>`，直接从内容开始
- 直接用面板的 CSS 变量：`var(--text-1)`、`var(--surface-1)`
- 直接用面板的类名：`.card`、`.btn`、`.btn.primary`、`.card-title`
- 插件 CSS 会被 `@scope` 限定在自己的容器里，不会污染面板

脚本能拿到的参数：

```js
root              // 本页面的容器 DOM
host.api()        // 请求插件 API
host.action()     // 调用动作
host.confirm()    // 二次确认弹窗，返回 0 = 确认
host.alert()      // 提示弹窗
action(name)      // 等价 host.action
toast(msg, type)  // 面板的提示条
esc(s)            // HTML 转义
```

**按钮由插件自己画** —— 面板不再把 `actions` 渲染成按钮栏，
布局、图标、二次确认都由你控制。

页面上任何 `<select>` 都会被自动美化成跟随主题的自绘下拉，
不用写额外代码。

---

## 异步弹窗

插件想让用户确认一件事时，用 `show_dialog`：

```rust
let show = host.show_dialog?;
let id = unsafe {
    show(
        host.ctx,
        Str::new("卸载 Nginx"),
        Str::new("将删除 runtime/ 目录。"),
        Str::new("取消|卸载"),   // 按钮，| 分隔
        300,                     // 超时秒数
    )
};
```

和文件选择一样是**异步**的：立即返回请求 ID，用户点完按钮宿主
通过 `on_dialog_result` 回调送回**被点击按钮的序号**。

约定：**最后一个按钮是确认**。

弹窗**点击外部不会关闭** —— 这是刻意设计，避免用户误触把正在
进行的操作丢掉。

---

## 数据通道的限制

面板的动作接口**没有请求体**，也拿不到结构化返回值。所以：

- 要传参数给动作 → 写进插件设置（`POST /api/plugins/<id>/settings`）
- 要从动作拿数据 → 把结果序列化成 JSON 塞进 `Outcome::message`

```rust
// 插件侧
Outcome::ok_owned(format!("{{\"running\":{},\"count\":{}}}", running, count))
```

```js
// 页面侧
const r = await action('info');
const data = JSON.parse(r.message);
```

手拼 JSON 时**一定要转义**，否则 Windows 路径里的反斜杠会把 JSON 弄坏。
示例插件的 `json_escape()` 可以直接抄。

---

## 几条硬规则

跨 DLL 边界有几条规则，违反会直接崩溃：

1. **只用 C ABI**：导出函数都是 `extern "C"`，结构体是 `#[repr(C)]`
2. **不能返回 Rust 容器**：`String` / `Vec` 两边分配器不同，释放会崩。
   用 `Str`（指针 + 长度）
3. **返回的字符串必须 `'static`**：用 `Str::from_static`
4. **状态用全局变量**：`Mutex` / `OnceLock`，别指望构造函数
5. **清理逻辑写在 `shutdown`**：不要放 `Drop` —— DLL 卸载时全局变量
   不保证析构

详细说明见 `plugin-sdk/examples/plugin-demo/README.md`。

---

## 目录说明

### release/

面板本体。**干净版** —— 只有 exe，没有日志、配置、数据目录，
首次启动会自己生成。

### plugin-sdk/

插件开发需要的全部源码：

| 路径 | 内容 |
|---|---|
| `crates/cezero-plugin-abi/` | ABI 定义（`HostApi`、`PluginVtable`、`Str`、`Code` 等） |
| `examples/plugin-demo/` | 完整示例插件，含四个页面和详细 README |
| `plugins/nginx/` | Nginx 插件完整源码，真实项目的参考 |

编译：

```bash
cd plugin-sdk
cargo build --release              # 全部
cargo build -p cezero-plugin-demo  # 只编译示例
```

### demo-package/

预编译好的示例插件，可以直接装进面板试用。

---

## 常见问题

**Q: 插件装上去不显示？**

检查 `plugin.toml` 的 `id` 是否与目录名一致，`[lib] file` 是否
与实际 DLL 文件名匹配。面板日志在 `logs/plugins/<id>.log`。

**Q: 页面是空白的？**

用浏览器开发者工具看 Console。常见原因是脚本里 `api()` 路径
多写了 `/api`（面板会自动加前缀）。

**Q: 修改了 HTML 但没生效？**

面板会缓存页面内容。在插件页点「重新扫描」，或者重启面板。

**Q: 弹窗没弹出来？**

`show_dialog` 需要面板页面处于打开状态。如果面板关着，发起会
返回 0（失败）。另外旧版插件 DLL 没有这个能力，需要重新编译。

**Q: 两个 ABI 副本？**

面板和 devkit 各有一份 `cezero-plugin-abi`。改 ABI 时两边都要同步，
否则会出现「编译通过但字段不存在」的情况。
