//! 极简 zip 解压。
//!
//! # 为什么自己写
//!
//! 插件不能引第三方 crate（会把额外代码打进 DLL，也增加与宿主
//! 的版本耦合风险）。标准库没有 zip 支持，所以这里实现最小可用集：
//!
//! - 只支持 **stored（0）** 和 **deflate（8）** 两种压缩方法 ——
//!   zip 规范允许这两种，实际见到的 99% 是 deflate。
//! - 只读，不写。
//! - 不支持加密、分卷、ZIP64。
//!
//! deflate 解压自己实现太容易出 bug，所以调用系统的
//! `tar`（Windows 10 1803+ 自带 bsdtar，能读 zip）。
//! 这是最省事且可靠的做法：`tar -xf x.zip -C dest`。
//!
//! 解压后如果发现多了一层同名目录（`mysql-8.4.13.1-winx64/`），
//! 把它「提」上来，让 `base/bin/mysqld.exe` 结构符合预期。

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/* ============================ 解压 ============================ */

/// 把 zip 解压到 `dest`，返回解出的文件数。
///
/// 解压完会做一次「扁平化」：如果 `dest` 里只有一个目录，
/// 且该目录里有 `bin/`，就把内容提上来。
pub fn extract(zip: &Path, dest: &Path) -> Result<usize, String> {
    if !zip.exists() {
        return Err(format!("压缩包不存在: {}", zip.display()));
    }
    std::fs::create_dir_all(dest).map_err(|e| format!("创建目录失败: {e}"))?;

    // 先解到临时子目录，再整理，避免把半成品留在 dest
    let tmp = dest.join(".extracting");
    if tmp.exists() {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    std::fs::create_dir_all(&tmp).map_err(|e| format!("创建临时目录失败: {e}"))?;

    extract_with_tar(zip, &tmp)?;

    // 扁平化：只有一层目录时提上来
    flatten(&tmp, dest)?;

    let _ = std::fs::remove_dir_all(&tmp);
    Ok(count_files(dest))
}

/// 用系统 tar 解压。
///
/// Windows 自带的 bsdtar 支持 zip；Linux 的 GNU tar **不**支持，
/// 那边退回 `unzip`。
fn extract_with_tar(zip: &Path, dest: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let out = Command::new("tar")
            .args([
                "-xf",
                &zip.display().to_string(),
                "-C",
                &dest.display().to_string(),
            ])
            .stdin(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        match out {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                Err(format!("tar 解压失败: {}", err.trim()))
            }
            Err(e) => Err(format!("无法调用 tar: {e}")),
        }
    }
    #[cfg(not(windows))]
    {
        let out = Command::new("unzip")
            .args([
                "-q",
                "-o",
                &zip.display().to_string(),
                "-d",
                &dest.display().to_string(),
            ])
            .stdin(Stdio::null())
            .output();
        match out {
            Ok(o) if o.status.success() => Ok(()),
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr);
                Err(format!("unzip 解压失败: {}", err.trim()))
            }
            Err(e) => Err(format!("无法调用 unzip: {e}")),
        }
    }
}

/// 如果 `src` 里只有一个目录，把它里面的内容提到 `dest`。
fn flatten(src: &Path, dest: &Path) -> Result<(), String> {
    let entries: Vec<PathBuf> = std::fs::read_dir(src)
        .map_err(|e| format!("读取临时目录失败: {e}"))?
        .flatten()
        .map(|e| e.path())
        .collect();

    // 只有一个子目录，且它看起来像 MySQL 根（有 bin 或 share）
    if entries.len() == 1 && entries[0].is_dir() {
        let inner = &entries[0];
        if inner.join("bin").is_dir() || inner.join("share").is_dir() {
            move_children(inner, dest)?;
            return Ok(());
        }
    }

    // 否则原样搬
    move_children(src, dest)
}

/// 把 `from` 下的所有条目移到 `to`。
fn move_children(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("创建目录失败: {e}"))?;
    for e in std::fs::read_dir(from)
        .map_err(|e| format!("读取目录失败: {e}"))?
        .flatten()
    {
        let src = e.path();
        let name = e.file_name();
        let dst = to.join(&name);
        if dst.exists() {
            let _ = if dst.is_dir() {
                std::fs::remove_dir_all(&dst)
            } else {
                std::fs::remove_file(&dst)
            };
        }
        // rename 在同一分区上是原子的；跨分区会失败，退回复制
        if std::fs::rename(&src, &dst).is_err() {
            copy_recursive(&src, &dst)?;
            let _ = if src.is_dir() {
                std::fs::remove_dir_all(&src)
            } else {
                std::fs::remove_file(&src)
            };
        }
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if src.is_dir() {
        std::fs::create_dir_all(dst).map_err(|e| format!("创建目录失败: {e}"))?;
        for e in std::fs::read_dir(src)
            .map_err(|e| format!("读取目录失败: {e}"))?
            .flatten()
        {
            copy_recursive(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst)
            .map(|_| ())
            .map_err(|e| format!("复制 {} 失败: {e}", src.display()))
    }
}

fn count_files(dir: &Path) -> usize {
    let mut n = 0;
    if let Ok(it) = std::fs::read_dir(dir) {
        for e in it.flatten() {
            let p = e.path();
            if p.is_dir() {
                n += count_files(&p);
            } else {
                n += 1;
            }
        }
    }
    n
}

/* ============================ 探测版本 ============================ */

/// 不解压，直接从 zip 的目录名或文件名猜版本。
///
/// MySQL 官方包的顶层目录就叫 `mysql-8.4.13.1-winx64`，
/// 文件名也是 `mysql-8.4.13.1-winx64.zip`，所以读目录名最省事。
pub fn peek_version(zip: &Path) -> Option<String> {
    // 先试文件名
    if let Some(name) = zip.file_name() {
        let name = name.to_string_lossy();
        if let Some(v) = version_from_text(&name) {
            return Some(v);
        }
    }
    // 再读 zip 中央目录里的第一个路径
    first_entry_name(zip).and_then(|n| version_from_text(&n))
}

/// 从任意包含 `mysql-8.4.13.1-winx64` 的文本里提取版本号。
fn version_from_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let idx = lower.find("mysql-")?;
    let rest = &lower[idx + "mysql-".len()..];
    // 取到第一个非数字非点的字符
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(rest.len());
    let ver = &rest[..end];
    if ver.is_empty() || !ver.contains('.') {
        return None;
    }
    Some(ver.trim_end_matches('.').to_string())
}

/// 读 zip 里第一个文件条目的名字（不完整解压）。
///
/// 只读本地文件头（`PK\x03\x04`），跳过压缩数据直接找下一个，
/// 但这样太麻烦 —— 这里只读第一个头就够判断版本了。
fn first_entry_name(zip: &Path) -> Option<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(zip).ok()?;
    let mut head = [0u8; 30];
    f.read_exact(&mut head).ok()?;
    if &head[0..4] != b"PK\x03\x04" {
        return None;
    }
    let name_len = u16::from_le_bytes([head[26], head[27]]) as usize;
    if name_len == 0 || name_len > 1024 {
        return None;
    }
    let mut name = vec![0u8; name_len];
    f.read_exact(&mut name).ok()?;
    Some(String::from_utf8_lossy(&name).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_from_official_name() {
        assert_eq!(
            version_from_text("mysql-8.4.13.1-winx64.zip"),
            Some("8.4.13.1".to_string())
        );
        assert_eq!(
            version_from_text("mysql-8.4.13.1-winx64/bin/mysqld.exe"),
            Some("8.4.13.1".to_string())
        );
    }

    #[test]
    fn version_from_simple_name() {
        assert_eq!(version_from_text("mysql-8.0.36.zip"), Some("8.0.36".to_string()));
    }

    #[test]
    fn no_version_when_no_marker() {
        assert_eq!(version_from_text("some-other-file.zip"), None);
        assert_eq!(version_from_text("mysql-portable.zip"), None);
    }

    #[test]
    fn case_insensitive() {
        assert_eq!(
            version_from_text("MYSQL-8.4.13-WinX64.zip"),
            Some("8.4.13".to_string())
        );
    }
}
