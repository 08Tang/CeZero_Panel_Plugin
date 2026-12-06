# MySQL 插件

便携版 MySQL 管理插件。**不注册系统服务**，所有文件都在插件目录自己的
`runtime/` 下 —— 删掉插件目录就等于彻底卸载。

当前适配 **MySQL 8.4**（实测 8.4.13.1）。

---

## 功能

| 页面 | 能做什么 |
| --- | --- |
| 概览 | 服务控制、状态、版本、端口、运行时长、进程号、作者 |
| 管理 | 未安装时显示安装流程；装好后是账号管理与端口设置 |
| 运行信息 | 版本、管理器版本、端口、进程、运行时长、各路径（只读） |
| 日志 | 读 mysqld 错误日志（可调行数） |

「管理」页会**随初始化状态切换内容**：

| 状态 | 显示内容 |
| --- | --- |
| 未安装 | 三步安装流程（选包 → 解压 → 初始化） |
| 已安装、未初始化 | 只有「初始化数据目录」+「重新安装」 |
| 已初始化 | root 密码 / 修改密码 / 强制改密 / 监听端口 / 卸载 MySQL |

「卸载 MySQL」固定放在管理页**最下方** —— 破坏性操作不该出现在首屏。
名字也不用「危险操作」「删除 runtime」这种说法：用户想表达的是
「把 MySQL 卸掉」，不是「删一个叫 runtime 的目录」。

判断依据是**是否初始化完成**，不是「是否安装」。因为已解压但没初始化时
MySQL 根本跑不起来（没有数据目录），这时候给用户看端口设置和改密表单
毫无意义 —— 他真正要做的只有一件事：点初始化。

概览页刻意**不显示**数据目录占用、root 密码、管理器版本 ——
前两个在「管理」，最后一个在「运行信息」。概览只放运行状态，
和 Nginx 插件的概览保持一致。

---

## 安装流程

分三步，故意不合成一步 —— 每步都可能失败，分开才好定位。

### ① 选择压缩包

从 [MySQL 官网](https://dev.mysql.com/downloads/mysql/) 下载
**Windows (x86, 64-bit), ZIP Archive**，不用解压，直接选那个 zip。

选完会读出版本号。如果主版本不是 8.4，页面会给出警告：
不同版本的 `my.ini` 配置项有差异，强行装可能起不来。

### ② 解压安装

解开到 `runtime/base/`，自动把压缩包里那层
`mysql-8.4.13.1-winx64/` 提平，让 `runtime/base/bin/mysqld.exe` 就位。

这一步只铺文件，不动数据目录，也不写系统服务。

**管理器版本**下拉框：

- `自动选择`（默认）：按压缩包版本号判定
- `MySQL 8.4.x`：强制按 8.4 的模板写配置

不同版本的 `my.ini` 差别不小。最典型的是 8.4 **移除了**
`query_cache_*`，写进去 mysqld 会直接拒绝启动。

### ③ 初始化数据目录

执行 `mysqld --initialize` 建系统库。**通常要十几到几十秒**，
期间不要关面板。

完成后 MySQL 会给出一个随机 root 密码，插件从错误日志里读出来：

```text
[Note] A temporary password is generated for root@localhost: xY9!kLm2#pQw
```

读到后**加密保存**到 `runtime/root.pw`，页面上可以随时「显示 / 复制」。

---

## 密码是怎么存的

用**机器绑定的流式 XOR + base64**，不是强加密，但够用：

- 密钥由「机器名 + 用户名 + 固定盐」派生，换台机器解不开。
  把整个插件目录拷走也拿不到明文密码。
- 存的是 base64，肉眼看不出内容。

**为什么不用 AES**：插件不能引第三方 crate（会把额外代码打进 DLL），
标准库没有加密原语。自己实现 AES 容易出错，反而更危险。
XOR + 机器绑定对「防止配置被随手拷走」这个威胁模型是够的。

需要更强保护时，应改用系统凭据管理器（Windows Credential Manager）。

---

## 踩过的坑

这几条都是实测踩出来的，写在这里避免以后「优化」时改回去。

### 不能加 `skip-name-resolve`

MySQL 初始化只建 `root@localhost`。加了 `skip-name-resolve` 后，
从 `127.0.0.1` 发起的 TCP 连接会被当成主机名 `127.0.0.1`，
匹配不到 `localhost`，直接报：

```text
ERROR 1130 (HY000): Host '127.0.0.1' is not allowed to connect
```

症状很迷惑：初始化成功、密码也对，就是登不进去。

### 改密必须带 `--connect-expired-password`

`--initialize` 生成的随机密码处于**已过期**状态，首次登录前不改密码
什么都做不了。不带这个参数会报：

```text
Please use --connect-expired-password option or invoke mysql in interactive mode
```

### 停止要用 `mysqladmin shutdown`，不能用 taskkill

面板以 Windows 服务运行时，它拉起的 mysqld 继承服务账户权限。
普通权限的进程去 `taskkill` 会被拒绝（`Access is denied`），
**加 `/F` 也不行**。

`mysqladmin shutdown` 是通过 MySQL 协议发关闭命令，由 mysqld 自己退出，
不需要进程权限。这是唯一可靠的办法。

### 强制改密不能用 TCP

`--skip-grant-tables` 会**强制关闭 TCP**，日志里能看到：

```text
ready for connections ... port: 0
[ERROR] TCP/IP, --shared-memory, or --named-pipe should be configured on NT OS
Aborting
```

加 `--port` / `--skip-networking=0` 都没用 —— 这个选项就是要把网络关掉。
所以临时实例必须带 `--enable-named-pipe`，客户端走 `--protocol=PIPE`。

另外这种模式下 `ALTER USER` 不可用，必须先 `FLUSH PRIVILEGES`
把权限表加载回来。

### 插件图标不能用 `<img src>` 引静态资源

`/api/plugins/<id>/ui/*` 需要 `Authorization` 头，而 `<img>` 标签不会带
token，必然 401。要么内联 SVG，要么走面板的 `pluginIconHtml`。

### 动作必须在 manifest 里声明

面板按 manifest 里 `[[actions]]` 的 id **精确匹配**转发。代码里实现了
但没声明的动作，调用会直接返回「动作不存在」—— 不会走到插件里。

`pick_zip` 就踩过这个：`do_pick_zip()` 写好了、`action` 分发也接上了，
唯独 `plugin.toml` 漏了声明，点「选择 zip」只弹一句「动作不存在」。

**改完动作记得同步 `plugin.toml`**，可以用下面这段核对：

```powershell
$toml = (Select-String plugin.toml -Pattern '^id = "([a-z_]+)"' -AllMatches).Matches |
        ForEach-Object { $_.Groups[1].Value }
$code = (Select-String src\lib.rs -Pattern '^\s+"([a-z_]+)" =>' -AllMatches).Matches |
        ForEach-Object { $_.Groups[1].Value }
$code | Where-Object { $_ -notin $toml }   # 代码有、manifest 没有 → 会报「动作不存在」
```

### 不要自动扫描插件目录里的 zip

原来 `do_install` / `do_probe` 在没设置 `__zip` 时会去插件目录找
`mysql-*.zip`，看起来贴心，实际很坑：用户把包丢进目录后，页面显示一个
他**没选过**的路径，点安装就装了，完全绕过「选择安装包」这一步。

现在只认用户通过文件选择器选中的路径，没有就显示「尚未选择压缩包」
并禁用安装按钮。

### 管理器版本：自动模式判不出适配版本时禁止安装

「管理器版本」的 `auto` 选项会按压缩包里的版本号决定用哪套配置模板。
下拉框里直接显示判定结果：

- 适配：`自动（MySQL 8.4.x）`
- 判不出适配版本：`自动（当前找不到适配的版本）`

第二种情况下**安装按钮禁用** —— 用错的模板写出来的 `my.ini` 会让
mysqld 直接拒绝启动，装了也是白装，不如当场拦住。想强行装就在下拉框
里手动选一个固定版本，那表示「我知道自己在干什么」，后端会放行。

判定逻辑在 `check_install_compatible()`，`do_install` 和 `do_probe`
共用同一个函数，避免页面说能装、点下去又报错。

> 注意：页面判断「是不是自动」必须用 `manager_choice`，不能用
> `manager_version` —— 后者是**实际生效**的版本，auto 时会被后端解析
> 成 `"8.4"`，拿它判断会永远得到「不是自动」，于是该禁用的按钮不禁用。

### 选完文件路径不显示，刷新才出来

`pick_file` 是**异步**的：`do_pick_zip` 只是把系统对话框弹出来并返回
一个 request id，真正的路径要等用户选完、宿主回调 `on_dialog_result`
之后才写进 `__zip`。

原来页面点完「选择 zip」固定 `sleep(700)` 就去取数 —— 用户选文件的
快慢完全不可控，慢一点就取到空值，页面显示「尚未选择压缩包」，必须
刷新才正常。

现在改成轮询等结果，并且**轮询序号而不是路径**：

```rust
// on_dialog_result 里，选完就 +1
let seq = get_setting("__zip_seq")... + 1;
set_setting("__zip_seq", &seq.to_string());
```

只比路径会漏一种情况：用户重新选**同一个**文件，路径没变，页面就
永远等不到。序号每次必 +1，不会漏。

页面每 400ms 探一次 `probe`，序号变大就认为选好了，最多等 120 秒。

### 初始化后误报「运行中」，页面状态和实际不符

初始化末尾会临时起一个 mysqld 去补建 `root@127.0.0.1` 账号，然后关掉。
问题是 `kill()` 只发终止信号，mysqld 真正退出（以及 `tasklist` 不再
列出它）还要约 **1.5 秒**。

这段时间里 `running_pid()` 会扫到这个正在退出的临时实例，把它当成主
实例 —— 管理页显示「运行中」的改密表单，用户以为能改密，点下去报错；
而概览页同时显示「已停止」，两个页面打架。刷新页面（等进程退干净了）
又恢复正常。

两层修正：

1. `TEMP_INSTANCE` 标志：临时实例运行期间 `running_pid()` 直接返回 0
   （对用户来说服务确实没起来）
2. `wait_gone(pid, timeout)`：关掉临时实例后**等它从进程表里彻底消失**
   再清缓存。不等的话清了也白清 —— 下次扫描还是能扫到它

顺序很重要：先解除标志，再等进程消失，最后清缓存。

### 页面要自己轮询状态

MySQL 的运行状态会在页面之外变化（在概览页点启动、mysqld 自己挂了、
初始化时的临时实例……）。不轮询的话页面会一直显示打开时的旧状态：

- 概览页：4 秒一次
- 管理页：5 秒一次，但**只有 installed / initialized / running 真的
  变了才重渲染** —— 否则用户正在填密码框，每 5 秒被清空一次很恼人

### 停止 MySQL 要 24 秒，面板一起卡死

这是最折腾的一个。停止实测 **24.65 秒**，整个面板跟着卡住。

根因链条：

1. `--initialize` 生成的初始密码带 **expired** 标记，MySQL 要求首次
   登录必须立刻改密，在那之前**任何语句都拒绝执行**：
   ```text
   ERROR 1820 (HY000): You must reset your password using ALTER USER
   statement before executing this statement.
   ```
2. 于是 `mysqladmin shutdown` 登录失败。而且 `mysqladmin` **根本不支持**
   `--connect-expired-password`（那是 `mysql` 客户端独有的），传了只会报
   `unknown option`。
3. 代码退到 `taskkill` 兜底，但面板以 Windows 服务运行时拉起的 mysqld
   权限更高，`taskkill` 被拒（Access is denied）。
4. 最后卡满 15 秒轮询才放弃 —— 加上前面的重试，总共 24 秒。

三处修正：

- **`activate_initial_password()`**：初始化一结束就把初始密码 ALTER 成
  同一个密码，清掉 expired 标记。这一步顺带把 `root@127.0.0.1` 账号
  建出来，原来那个「临时起实例建账号」的 `create_tcp_account` 可以删了。
- **`shutdown_via_admin()` 改用 `mysql` 客户端**执行 `SHUTDOWN` 语句，
  它支持过期密码参数；超时从 30 秒降到 15 秒。
- **`do_stop` 的等待**从 15 秒降到 8 秒，且用 `wait_gone`（200ms 一次）。

**结果：24.65 秒 → 1.4 秒。**

### 自动启动 / 停用 / 退出 / 卸载，各自的行为

| 场景 | 行为 | 在哪实现 |
| --- | --- | --- |
| 面板启动、启用插件 | 勾了「面板启动时自动启动」就拉起 mysqld | `mysql_init` 里读 `auto_start` |
| 停用插件 | **先停 MySQL 再卸载 DLL** | `[lifecycle] on_disable` → `before_disable` |
| 面板退出 | 停 MySQL（除非勾了「继续运行」） | `mysql_shutdown` 里走 `SHUTDOWN` 语句 |
| 卸载 runtime | **运行中直接拒绝**，要求先停止 | `do_uninstall_runtime` 开头 `is_running()` |

面板的设计是「停用插件只调 `shutdown`，不调 `stop`」—— 因为停用 Nginx
插件不等于要下线网站。所以 MySQL 想在停用时停服务，必须靠 manifest 的
`[lifecycle] on_disable` 钩子，不能指望 `shutdown`。

`mysql_shutdown` 里也不能用 `taskkill`：面板以服务运行时权限不够，
必须走 MySQL 协议发 `SHUTDOWN` 让 mysqld 自己退。

---

## 性能

概览页每 4 秒轮询一次状态，`info` 动作必须够快。最初它要 **2000ms**，
比 Nginx 插件明显慢，原因有三个：

### ① 统计数据目录大小（已删除）

`dir_size()` 递归遍历 `runtime/data`，227MB / 上万个文件要 **1.5~2 秒**。

这个数字概览页本来也不该显示（Nginx 的概览就没有），所以直接把统计
逻辑和 `data_size` 字段一起去掉了 —— 不是加缓存绕过去，而是不统计。

### ② 探测未监听的端口

Windows 连接**未监听**的 localhost 端口不会立刻 RST，而是重试 SYN
约 **2 秒**才失败。`connect_timeout` 设 400ms 也拦不住 —— 它只是上限，
内核该重试还是重试。

两个修正：超时降到 120ms（真监听的端口 1ms 内就握手完成）；
**进程没在跑时干脆不探测**（一定连不上，纯浪费）。

### ③ 扫进程找 PID

判断存活要跑 `tasklist`，单次 **250~350ms**。现在三级缓存：
2 秒内确认活着直接返回 → 已知 PID 验证 → 真去扫（结果含「没找到」
也缓存）。启动/停止后主动清缓存，状态立即反映。

**优化结果**：停止状态 2000ms → **1ms**；运行状态 263ms → **平均 41ms**
（多数 2ms，偶发 150ms 是缓存过期后重新扫描）。

---

## 未安装时的行为

界面会**禁用或隐藏**没意义的操作，而不是让用户点了才报错：

- **概览**：状态显示「未安装」，只留引导卡片和「前往管理」，不渲染服务控制
- **管理**：显示三步安装流程；账号区和端口输入框都不出现
- **运行信息**：只显示「尚未安装」提示

已解压但未初始化时，管理页只保留「初始化数据目录」+「重新安装」——
前两步已完成，收起来避免用户在一堆步骤里找该点哪儿。

初始化完成后，安装流程自动消失，切到账号 + 端口。

---

## 目录结构

```text
plugins/mysql/
├── plugin.toml          # 清单：页面、动作、设置、生命周期钩子
├── mysql.dll            # 编译产物
├── ui/
│   ├── mysql.svg        # 插件图标
│   ├── overview.html    # 概览
│   ├── manage.html      # 管理（安装流程 + 账号 + 端口）
│   ├── runtime.html     # 运行信息
│   ├── logs.html        # 日志
│   └── uninstall.html   # 卸载选项页
└── runtime/             # 运行时（全在这，删掉即彻底卸载）
    ├── base/            # 解压出来的 MySQL
    ├── data/            # 数据目录
    ├── logs/error.log
    ├── my.ini
    └── root.pw          # 加密保存的 root 密码
```

---

## 开发

```powershell
# 编译
cargo build -p cezero-plugin-mysql --release

# 测试（17 项，含配置项与密码解析的回归测试）
cargo test -p cezero-plugin-mysql

# 静态检查
cargo clippy -p cezero-plugin-mysql --all-targets -- -D warnings
```

编译产物 `target/release/cezero_plugin_mysql.dll` 改名成 `mysql.dll`
放进插件目录即可。

**替换 DLL 前必须先停用插件** —— 文件被占用时替换会失败。

---

## 已知限制

- 只适配 8.4。8.0 / 9.x 未测试，配置模板可能不适用。
- 不支持多实例（一个插件目录只跑一个 mysqld）。
- 强制改密需要停服一次，期间数据库不可用。
- 密码加密是机器绑定的，换机器/换用户后旧密码文件解不开，
  需要用「强制修改密码」重置。
