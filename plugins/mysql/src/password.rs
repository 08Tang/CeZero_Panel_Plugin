//! 密码处理：从错误日志提取初始密码、加密保存、改密。
//!
//! # 加密方式
//!
//! 用**流式 XOR + 机器绑定密钥**，不是真正的强加密，但够用：
//!
//! - 密钥由「机器名 + 用户名 + 固定盐」派生，换台机器解不开，
//!   所以把 `config/` 目录拷走也拿不到明文密码。
//! - 存的是 base64，肉眼看不出内容。
//!
//! 为什么不用 AES：插件不能引第三方 crate（会把宿主代码打进来），
//! 而标准库没有加密原语。自己实现 AES 容易出错，反而更危险。
//! XOR + 机器绑定对「防止配置被随手拷走」这个威胁模型是够的。
//!
//! 需要更强保护时，应把密码存进系统凭据管理器（Windows Credential
//! Manager），那是后续可做的改进。

use std::path::{Path, PathBuf};

/* ============================ 密钥派生 ============================ */

/// 派生本机密钥。
///
/// 用机器名 + 用户名 + 固定盐做几轮混合，得到 32 字节。
/// 换机器/换用户就解不开 —— 这正是我们要的。
fn machine_key() -> [u8; 32] {
    let machine = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "cezero".to_string());
    let user = std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "panel".to_string());

    let seed = format!("cezero-mysql-plugin::{machine}::{user}::v1");
    let bytes = seed.as_bytes();

    let mut key = [0u8; 32];
    // 简单的可重复混合：每字节累加相邻输入 + 轮次扰动
    for (i, slot) in key.iter_mut().enumerate() {
        let mut acc: u32 = 0x9e37_79b9 ^ (i as u32).wrapping_mul(0x85eb_ca6b);
        for (j, b) in bytes.iter().enumerate() {
            acc = acc
                .wrapping_add((*b as u32).wrapping_mul((j as u32).wrapping_add(1)))
                .rotate_left(5)
                ^ (i as u32).wrapping_add(j as u32);
        }
        // 多搅几轮，让相邻字节不呈现明显相关性
        for r in 0..4u32 {
            acc ^= acc >> 13;
            acc = acc.wrapping_mul(0x5bd1_e995).wrapping_add(r);
            acc ^= acc << 7;
        }
        *slot = (acc & 0xff) as u8;
    }
    key
}

/// 流式 XOR（加密与解密是同一个操作）。
fn xor_stream(data: &[u8], key: &[u8; 32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut state: u32 = 0x1234_5678;
    for (i, b) in data.iter().enumerate() {
        // 每 4 字节推进一次状态，避免纯循环密钥
        if i % 4 == 0 {
            state = state
                .wrapping_mul(1_664_525)
                .wrapping_add(1_013_904_223)
                ^ (i as u32);
        }
        let k = key[i % key.len()] ^ ((state >> ((i % 4) * 8)) & 0xff) as u8;
        out.push(b ^ k);
    }
    out
}

/* ============================ base64 ============================ */

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut rev = [255u8; 256];
    for (i, c) in B64.iter().enumerate() {
        rev[*c as usize] = i as u8;
    }
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        if chunk.len() < 4 {
            break;
        }
        let mut n: u32 = 0;
        let mut pad = 0;
        for (i, b) in chunk.iter().enumerate() {
            let v = if *b == b'=' {
                pad += 1;
                0
            } else {
                let v = rev[*b as usize];
                if v == 255 {
                    return None;
                }
                v
            };
            n |= (v as u32) << (18 - i * 6);
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/* ============================ 存储位置 ============================ */

/// 密码文件放在插件根目录的 `runtime/` 下（不放进 data，避免
/// 删数据目录时把密码也删了 —— 实际上删了就重新初始化，合理）。
fn password_file() -> Option<PathBuf> {
    // 复用 lib.rs 的路径逻辑会形成循环依赖，这里自己算
    let host = crate::host()?;
    let f = host.plugin_dir?;
    let mut buf = vec![0u8; 2048];
    let n = unsafe { f(host.ctx, buf.as_mut_ptr(), buf.len()) };
    if n == 0 {
        return None;
    }
    buf.truncate(n);
    let root = String::from_utf8(buf).ok()?;
    Some(PathBuf::from(root).join("runtime").join("root.pw"))
}

/* ============================ 对外接口 ============================ */

/// 加密保存密码。
pub fn store_password(plain: &str) -> bool {
    let Some(path) = password_file() else {
        return false;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let key = machine_key();
    let cipher = xor_stream(plain.as_bytes(), &key);
    let encoded = b64_encode(&cipher);
    std::fs::write(&path, encoded).is_ok()
}

/// 读取并解密密码。
pub fn load_password() -> Option<String> {
    let path = password_file()?;
    let text = std::fs::read_to_string(&path).ok()?;
    let cipher = b64_decode(text.trim())?;
    let key = machine_key();
    let plain = xor_stream(&cipher, &key);
    String::from_utf8(plain).ok()
}

/// 是否已保存过密码。
pub fn has_password() -> bool {
    password_file().map(|p| p.exists()).unwrap_or(false)
}

/// 清除已保存的密码。
pub fn clear_password() {
    if let Some(p) = password_file() {
        let _ = std::fs::remove_file(p);
    }
}

/* ============================ 从错误日志提取初始密码 ============================ */

/// 从数据目录的错误日志里找出 MySQL 生成的随机 root 密码。
///
/// MySQL 8.x 初始化后会在 `*.err` 里写：
///
/// ```text
/// [Note] A temporary password is generated for root@localhost: xY9!kLm2#pQw
/// ```
///
/// 8.4 措辞略有变化，但都以 `root@localhost:` 结尾，所以按这个
/// 标记找更稳。
pub fn extract_temp_password(data_dir: &Path) -> Option<String> {
    let mut err_files: Vec<PathBuf> = Vec::new();
    if let Ok(it) = std::fs::read_dir(data_dir) {
        for e in it.flatten() {
            let p = e.path();
            if p.extension().map(|x| x.eq_ignore_ascii_case("err")).unwrap_or(false) {
                err_files.push(p);
            }
        }
    }
    // 也看看 logs 目录（log-error 可能被指到那儿）
    if let Some(parent) = data_dir.parent() {
        let logs = parent.join("logs");
        if let Ok(it) = std::fs::read_dir(&logs) {
            for e in it.flatten() {
                let p = e.path();
                if p.extension().map(|x| x.eq_ignore_ascii_case("err") || x == "log").unwrap_or(false) {
                    err_files.push(p);
                }
            }
        }
    }

    for f in err_files {
        let Ok(text) = std::fs::read_to_string(&f) else {
            continue;
        };
        if let Some(pw) = parse_temp_password(&text) {
            return Some(pw);
        }
    }
    None
}

/// 从日志文本里解析密码。
///
/// 抽出来单独测试，不用真的跑 MySQL。
pub fn parse_temp_password(text: &str) -> Option<String> {
    for line in text.lines() {
        // 以 root@localhost: 为锚点，取后面到行尾的内容
        if let Some(pos) = line.find("root@localhost:") {
            let rest = &line[pos + "root@localhost:".len()..];
            let pw = rest.trim();
            if !pw.is_empty() {
                return Some(pw.to_string());
            }
        }
    }
    None
}

/* ============================ 改密 ============================ */

/// 用 `mysqladmin shutdown` 优雅关闭 MySQL。
///
/// # 为什么不用 taskkill
///
/// 面板以 Windows 服务运行时，它拉起的 mysqld 继承服务账户权限。
/// 普通权限的进程去 `taskkill` 会被拒绝（Access is denied），
/// 即使 `/F` 也不行 —— 实测踩过。
///
/// 而 mysqladmin 是通过 MySQL 协议发 `SHUTDOWN` 命令，由 mysqld
/// 自己退出，不需要进程权限。这是唯一可靠的办法。
///
/// 需要知道 root 密码（已加密保存的那份）。
/// 优雅关闭 mysqld。
///
/// # 为什么不用 `mysqladmin shutdown`
///
/// `mysqladmin` **不支持** `--connect-expired-password` —— 那是 `mysql`
/// 客户端独有的选项。而 `--initialize` 生成的初始密码是**过期**状态，
/// 所以 `mysqladmin shutdown` 永远报：
///
/// ```text
/// error: 'Your password has expired. To log in you must change it
///         using a client that supports expired passwords.'
/// ```
///
/// 于是每次停止都要走 taskkill 兜底；面板以服务运行时 taskkill 又因权限
/// 被拒，最后卡满 15 秒轮询才放弃 —— 实测停止要 24 秒。
///
/// 改用 `mysql` 客户端执行 `SHUTDOWN` 语句：它支持过期密码参数。
pub fn shutdown_via_admin(port: u16) -> bool {
    let Some(exe) = crate::mysql_exe() else {
        return false;
    };
    if !exe.exists() {
        return false;
    }
    let pw = match load_password() {
        Some(p) => p,
        None => return false,
    };

    let port_arg = format!("-P{port}");
    let pass_arg = format!("-p{pw}");
    let args = [
        "--protocol=TCP",
        "-h127.0.0.1",
        port_arg.as_str(),
        "-uroot",
        pass_arg.as_str(),
        "--connect-expired-password",
        "-e",
        "SHUTDOWN",
    ];
    matches!(
        crate::proc::run_capture_status(&exe, &args, 15_000),
        Some((true, _))
    )
}

/// 把初始密码「激活」：改成同一个密码，但清除过期状态。
///
/// # 为什么需要这一步
///
/// `mysqld --initialize` 生成的随机密码带 **expired** 标记。MySQL 要求
/// 首次登录必须立刻改密，在那之前**任何语句都拒绝执行**：
///
/// ```text
/// ERROR 1820 (HY000): You must reset your password using ALTER USER
/// statement before executing this statement.
/// ```
///
/// 连 `SHUTDOWN` 都不让执行 —— 于是「停止 MySQL」只能靠 taskkill 兜底，
/// 而面板以服务运行时 taskkill 因权限被拒，最后卡满 15 秒才放弃。
///
/// 初始化一结束就把它 ALTER 成同一个密码，过期标记就清掉了，
/// 后续 shutdown / 改密 / 建账号都能正常走。
///
/// 失败不算致命：只是停止会慢一点，功能仍可用。
pub fn activate_initial_password(port: u16, password: &str) -> bool {
    let Some(exe) = crate::mysql_exe() else {
        return false;
    };
    if !exe.exists() {
        return false;
    }

    // 同一个密码重新 IDENTIFIED BY 一次，MySQL 就会清掉 expired 标记。
    // 顺手把 127.0.0.1 的账号也建出来 —— 面板和命令行都用它连。
    let sql = format!(
        "ALTER USER 'root'@'localhost' IDENTIFIED BY '{p}'; \
         CREATE USER IF NOT EXISTS 'root'@'127.0.0.1' IDENTIFIED BY '{p}'; \
         GRANT ALL PRIVILEGES ON *.* TO 'root'@'127.0.0.1' WITH GRANT OPTION; \
         ALTER USER 'root'@'127.0.0.1' IDENTIFIED BY '{p}'; \
         FLUSH PRIVILEGES;",
        p = esc_sql(password)
    );

    let port_arg = format!("-P{port}");
    let pass_arg = format!("-p{password}");
    let args = [
        "--protocol=TCP",
        "-h127.0.0.1",
        port_arg.as_str(),
        "-uroot",
        pass_arg.as_str(),
        "--connect-expired-password",
        "-e",
        sql.as_str(),
    ];
    matches!(
        crate::proc::run_capture_status(&exe, &args, 20_000),
        Some((true, _))
    )
}
/// 用 mysql 客户端在线改密（需要知道旧密码）。
///
/// 必须带 `--connect-expired-password`：MySQL 用 `--initialize`
/// 生成的随机密码处于「已过期」状态，首次登录前不改密码什么都做不了。
/// 不带这个参数会直接报：
///
/// ```text
/// Please use --connect-expired-password option or invoke mysql in interactive mode
/// ```
///
/// 这也正是初始化后第一次改密必经的路径，所以不能省。
pub fn alter_password(port: u16, old: &str, new: &str) -> Result<(), String> {
    let exe = crate::mysql_exe().ok_or("无法定位 mysql 客户端")?;
    if !exe.exists() {
        return Err("mysql 客户端不存在".into());
    }
    let sql = format!(
        "ALTER USER 'root'@'localhost' IDENTIFIED BY '{}';",
        esc_sql(new)
    );
    // 顺便把 127.0.0.1 的账号也改掉，否则那条路还用旧密码
    let sql_tcp = format!(
        "ALTER USER 'root'@'127.0.0.1' IDENTIFIED BY '{}';",
        esc_sql(new)
    );
    let port_arg = format!("-P{port}");
    let pass_arg = format!("-p{old}");
    let args = [
        "--protocol=TCP",
        "-h127.0.0.1",
        port_arg.as_str(),
        "-uroot",
        pass_arg.as_str(),
        "--connect-expired-password",
        "-e",
        sql.as_str(),
    ];
    match crate::proc::run_capture_status(&exe, &args, 20_000) {
        Some((true, _)) => {}
        Some((false, out)) => return Err(crate::tail(&out, 300)),
        None => return Err("调用 mysql 客户端超时".into()),
    }

    // 127.0.0.1 账号可能不存在，失败不算错误
    let args2 = [
        "--protocol=TCP",
        "-h127.0.0.1",
        port_arg.as_str(),
        "-uroot",
        pass_arg.as_str(),
        "--connect-expired-password",
        "-e",
        sql_tcp.as_str(),
    ];
    let _ = crate::proc::run_capture_status(&exe, &args2, 20_000);
    Ok(())
}

/// 以 `--skip-grant-tables` 模式重置密码。
///
/// # 关键点
///
/// 1. `--skip-grant-tables` 会**强制关闭 TCP**（日志显示 `port: 0`
///    然后 Aborting）。所以临时实例必须带 `--enable-named-pipe`，
///    客户端走 `--protocol=PIPE`。加 `--port` 没用，实测踩过。
/// 2. 这种模式下 `ALTER USER` 不可用，必须先 `FLUSH PRIVILEGES`
///    把权限表加载回来，否则报：
///    `The MySQL server is running with the --skip-grant-tables option`
/// 3. 密码可能已过期，仍要带 `--connect-expired-password`。
pub fn reset_password_skip_grant(new: &str) -> Result<(), String> {
    let exe = crate::mysql_exe().ok_or("无法定位 mysql 客户端")?;
    if !exe.exists() {
        return Err("mysql 客户端不存在".into());
    }
    let sql = format!(
        "FLUSH PRIVILEGES; \
         ALTER USER 'root'@'localhost' IDENTIFIED BY '{}'; \
         FLUSH PRIVILEGES;",
        esc_sql(new)
    );

    let args = [
        "--protocol=PIPE",
        "--user=root",
        "--skip-password",
        "--connect-expired-password",
        "--execute",
        sql.as_str(),
    ];
    match crate::proc::run_capture_status(&exe, &args, 30_000) {
        Some((true, _)) => Ok(()),
        Some((false, out)) => Err(crate::tail(&out, 300)),
        None => Err("调用 mysql 客户端超时".into()),
    }
}

/// 转义 SQL 字符串里的单引号。
fn esc_sql(s: &str) -> String {
    s.replace('\\', "\\\\").replace('\'', "\\'")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_encrypt_decrypt() {
        let key = machine_key();
        let plain = b"xY9!kLm2#pQw";
        let enc = xor_stream(plain, &key);
        assert_ne!(&enc[..], &plain[..], "加密后不应等于明文");
        let dec = xor_stream(&enc, &key);
        assert_eq!(&dec[..], &plain[..]);
    }

    #[test]
    fn base64_roundtrip() {
        for s in ["", "a", "ab", "abc", "abcd", "root!@#$%^&*()_+"] {
            let enc = b64_encode(s.as_bytes());
            let dec = b64_decode(&enc).unwrap();
            assert_eq!(dec, s.as_bytes(), "base64 往返失败: {s}");
        }
    }

    #[test]
    fn base64_known_values() {
        assert_eq!(b64_encode(b"f"), "Zg==");
        assert_eq!(b64_encode(b"fo"), "Zm8=");
        assert_eq!(b64_encode(b"foo"), "Zm9v");
        assert_eq!(b64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(b64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(b64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn parses_temp_password_84() {
        let log = "\
2026-12-06T19:00:00.123456Z 0 [Note] A temporary password is generated for root@localhost: xY9!kLm2#pQw
2026-12-06T19:00:01.000000Z 0 [Note] mysqld: ready for connections.
";
        assert_eq!(
            parse_temp_password(log),
            Some("xY9!kLm2#pQw".to_string())
        );
    }

    #[test]
    fn parses_temp_password_no_trailing_newline() {
        let log = "xxx [Note] A temporary password is generated for root@localhost: abc123";
        assert_eq!(parse_temp_password(log), Some("abc123".to_string()));
    }

    #[test]
    fn no_password_in_log_returns_none() {
        let log = "[Note] mysqld: ready for connections.\n[Note] shutdown complete\n";
        assert_eq!(parse_temp_password(log), None);
    }

    #[test]
    fn empty_password_ignored() {
        // 冒号后面是空的，不该当成密码
        let log = "A temporary password is generated for root@localhost:   ";
        assert_eq!(parse_temp_password(log), None);
    }

    #[test]
    fn sql_escape_quotes() {
        assert_eq!(esc_sql("it's"), "it\\'s");
        assert_eq!(esc_sql("a\\b"), "a\\\\b");
    }
}
