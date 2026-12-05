# Nginx 插件

辞零面版的 Nginx 管理插件。把 Windows 便携版 Nginx 包装成面板插件，
提供安装、启停、重载、日志查看、配置编辑。

## 界面

**面板卡片（`plugin.toml` 里没标 `hidden` 的动作）**

```
服务控制   [启动] [停止] [重启] [重载配置]
```

只有这四个常用操作。

**插件页面（内联注入，四个标签页）**

```
概览 │ 运行日志 │ 配置文件 │ 运行信息
────────────────────────────────────
● 运行中              PID 33336, 36608 · 端口 80
┌─────────┬─────────┬─────────┬─────────┐
│ 版本     │ 端口     │ 运行时长 │ 进程数   │
│ 1.31.10 │ 80·监听  │ 2 秒    │ 2       │
└─────────┴─────────┴─────────┴─────────┘

Nginx 管理
点「安装 Nginx」会弹窗让你选择安装包（nginx-*.zip），选好后自动解压到 runtime/。
[安装 Nginx]                                     [重新检测]
```

概览页的「Nginx 管理」只放**安装 / 重装 / 卸载**这类管理操作。
启动、停止、重启、重载已经在面板顶部的「服务控制」卡片上，这里不重复。

安装和重装都会**弹窗让用户选安装包**（`nginx-*.zip`），不会自己去插件
目录里翻。选完后插件自动继续，不用再点第二次。

| 状态 | 按钮 |
|---|---|
| 未安装 | `[安装 Nginx]` |
| 已安装 | `[重装] [卸载]` |

页面**不是 iframe**——HTML 被拆成「样式 / 结构 / 脚本」三段直接注入面板的
DOM，所以字体、间距、滚动条、主题变量都和面板一致，看起来就是面板的一部分。

## 目录结构

```
plugins/nginx/
├── plugin.toml          插件清单
├── nginx.dll            插件实现（编译产物）
├── nginx.zip            Nginx 便携版安装包（安装时在这里选）
├── runtime/             安装后的 Nginx（安装动作解压到这里）
│   ├── nginx.exe
│   ├── conf/nginx.conf
│   ├── html/
│   └── logs/
└── ui/
    ├── overview.html    概览（状态 + 管理）
    ├── logs.html        运行日志
    ├── config.html      配置文件编辑
    └── info.html        运行信息
```

## 编译部署

```bash
cargo build -p cezero-plugin-nginx --release

cp target/release/cezero_plugin_nginx.dll <面板>/plugins/nginx/nginx.dll
cp plugins/nginx/plugin.toml                <面板>/plugins/nginx/
cp plugins/nginx/ui/*.html                  <面板>/plugins/nginx/ui/
cp nginx-1.31.10.zip                        <面板>/plugins/nginx/nginx.zip
```

面板里「插件」页 → 重新扫描 → 启用。

> **改 DLL 前要先停用插件**，否则文件被占用无法覆盖。
> 改 `plugin.toml` / `ui/*.html` 不用停用，重新扫描即可。

## 功能

| 功能 | 位置 | 说明 |
|---|---|---|
| 安装 | 概览页 | 把 `nginx*.zip` 解压到 `runtime/`，创建 logs/temp，校验配置 |
| 卸载 | 概览页 | 停止服务并删除 `runtime/`（含配置与日志） |
| 启动 | 卡片 + 概览 | 拉起 `nginx.exe`，等端口真正监听才报成功 |
| 停止 | 卡片 + 概览 | `nginx -s quit` 优雅退出，超时 `taskkill` 强制结束 |
| 重启 | 卡片 + 概览 | 停止 + 启动 |
| 重载配置 | 卡片 + 概览 | 先 `nginx -t` 校验，通过才 `-s reload`（不中断连接） |
| 运行日志 | 日志页 | 读 `error.log` / `access.log`，可调行数、自动刷新 |
| 配置文件 | 配置页 | 编辑 `nginx.conf`，保存前备份 `.bak`，保存后自动校验 |
| 运行信息 | 信息页 | 版本、PID、端口、运行时长、各路径 |

## 关键设计

### 安装为什么要弹窗选包

早期版本会自动去插件目录里找 `nginx*.zip`。问题是用户根本不知道插件
到底用了哪个包——目录里放两个 zip 时更是一头雾水。

现在改成**显式选择**：点安装 → 弹出面板的文件选取器 → 用户挑 zip → 自动安装。

这里有个接口限制：宿主的 `pick_file` 是**异步**的。

```
插件                          宿主                    面板前端
 │                             │                         │
 ├─ pick_file("选择安装包") ───▶│                         │
 │◀── 立即返回 request_id ──────┤                         │
 │                             ├──── 弹出选取器 ────────▶│
 │                             │                         │ 用户选文件
 │                             │◀───── 选定路径 ─────────┤
 │◀── on_dialog_result ────────┤                         │
 │                             │                         │
 ├─ 真正解压安装                │                         │
```

所以动作只能「发起请求」，不能「等结果」——否则会阻塞宿主线程。
用 `pending` 记下这次选择的**目的**（首次安装还是重装），回调到达时
才知道该干什么：

```rust
enum PendingAction {
    Install,    // 选完直接解压
    Reinstall,  // 选完先卸载再解压
}
```

动作本身只返回「请在弹出的窗口中选择安装包」，安装结果通过面板的
右下角通知和日志反馈。

**注意**：选取器需要面板页面处于打开状态。纯 API 调用（没有浏览器）
会拿不到选取器，此时返回「无法打开选择窗口」。

### 为什么用相对路径启动

`nginx.exe` 用**相对路径**找 `conf/` 和 `logs/`。工作目录不对的话，
它会去找编译时的默认路径（通常是 `C:\nginx\conf`）然后启动失败。

```rust
fn nginx_command(exe: &Path) -> Command {
    let mut cmd = Command::new(exe);
    if let Some(dir) = runtime_dir() {
        cmd.current_dir(dir);   // ← 关键
    }
    cmd.creation_flags(0x0800_0000);  // CREATE_NO_WINDOW，不弹黑框
    cmd
}
```

### 为什么启动要等端口

`Command::spawn()` 返回成功只代表**进程起来了**，不代表 Nginx 监听成功。
配置有错时 Nginx 会立刻退出，但 `spawn` 早就返回 `Ok` 了。

所以启动后轮询端口，最多等 8 秒，没监听就报失败并提示看日志。

### 为什么停止要分两步

`nginx -s quit` 是优雅退出：master 通知 worker 处理完当前请求再退。
但 worker 卡住时可能一直不退，所以等 15 秒后 `taskkill /F` 兜底。

### 端口从配置文件解析

端口**不存设置项**，每次从 `conf/nginx.conf` 的 `listen` 指令现读：

```nginx
server {
    listen       8080;              ← 取这个
    listen       [::]:8080;
}
```

因为端口是配置文件的真相。用户可能直接改 `nginx.conf`，也可能在配置页里
编辑保存；如果单独存一份设置，两边迟早不同步。

### 数据通道：宿主接口的限制

面板只给插件页面两类接口：`action(id)` 和 `status()`。

**`action` 没有请求体**，而且宿主对 action id 做**精确匹配**，所以：

- 带参数的调用 → 参数走**插件设置**（`POST /api/plugins/nginx/settings`）
- 返回数据 → 塞进 `Outcome::message`，页面当 JSON 解析

| 通道 | 用途 | 键名 |
|---|---|---|
| settings | 保存配置内容 | `__conf` |
| settings | 日志文件名 | `__log_file`（`error` / `access`） |
| settings | 日志行数 | `__log_lines` |

这些 `__` 开头的键是内部用的。`plugin.toml` 里**没有** `[[settings]]` 段，
所以面板不会渲染「插件设置」卡片。

### 中文编码

中文 Windows 上 Nginx 输出是 GBK，配置文件也可能带 BOM。
直接当 UTF-8 解会乱码，所以：

- 读控制台输出：先 UTF-8，失败走 `MultiByteToWideChar(CP_GBK)`
- 读文本文件：去 BOM → 同上
- 写配置：统一 UTF-8

插件不引第三方 crate（`encoding_rs` 会让 DLL 大不少），
所以直接声明了 `MultiByteToWideChar`。

## 状态码

| 场景 | 码 |
|---|---|
| 成功 | `0` |
| 已在运行 | `-2` |
| 未在运行 | `-3` |
| 端口被占用 | `-5` |
| 启动失败 / 内部错误 | `-6` |
| 未安装 / 找不到安装包 | `-7` |

## 测试

```bash
cargo test -p cezero-plugin-nginx
```

10 项单元测试：base64 往返、JSON 转义、动作 id 解析、listen 端口解析、
tasklist CSV 解析、时长格式化、BOM 处理。

## 已知限制

- **只支持 Windows**。Linux/macOS 的路径和控制方式不同，未适配。
- **端口被占用时启动直接失败**。Nginx 遇到端口冲突会静默退出，
  不主动检查的话面板会显示「启动成功」但实际没起来。
- **卸载会删除配置和日志**。`runtime/` 整个删掉，没有单独的「重置配置」。
- **配置保存是整体覆盖**，没有 diff 或分段编辑。
- **不随面板自动启动**。Nginx 是用户显式管理的服务，
  面板重启不该悄悄把 Web 服务拉起来。
