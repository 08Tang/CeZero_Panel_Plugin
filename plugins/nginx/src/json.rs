//! 极简 JSON 解析器。
//!
//! # 为什么不引 serde
//!
//! 插件是 cdylib，每个依赖都会进 DLL。serde + serde_json 大约会
//! 增加 200KB 以上，而我们只需要读几个字段。这里手写一个够用的。
//!
//! # 支持范围
//!
//! - 对象、数组、字符串、数字、布尔、null
//! - `\uXXXX` 转义（含代理对）
//! - 注释**不**支持（JSON 标准不允许，我们也用不到）
//!
//! 不支持：NaN/Infinity、尾随逗号（这些都不是合法 JSON）。

use std::collections::BTreeMap;

/// JSON 值。
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Number(f64),
    String(String),
    Array(Vec<Value>),
    Object(BTreeMap<String, Value>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Value::Number(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn as_object(&self) -> Option<&BTreeMap<String, Value>> {
        match self {
            Value::Object(o) => Some(o),
            _ => None,
        }
    }
}

/// 解析 JSON 文本。
pub fn parse(text: &str) -> Result<Value, String> {
    let mut p = Parser {
        s: text.as_bytes(),
        i: 0,
    };
    p.skip_ws();
    let v = p.value()?;
    p.skip_ws();
    if p.i < p.s.len() {
        return Err(format!("JSON 末尾有多余内容（位置 {}）", p.i));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn skip_ws(&mut self) {
        while self.i < self.s.len() {
            match self.s[self.i] {
                b' ' | b'\t' | b'\n' | b'\r' => self.i += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn expect(&mut self, c: u8) -> Result<(), String> {
        if self.peek() == Some(c) {
            self.i += 1;
            Ok(())
        } else {
            Err(format!(
                "期望 '{}' 但遇到 {:?}（位置 {}）",
                c as char,
                self.peek().map(|b| b as char),
                self.i
            ))
        }
    }

    fn value(&mut self) -> Result<Value, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.object(),
            Some(b'[') => self.array(),
            Some(b'"') => Ok(Value::String(self.string()?)),
            Some(b't') => {
                self.literal(b"true")?;
                Ok(Value::Bool(true))
            }
            Some(b'f') => {
                self.literal(b"false")?;
                Ok(Value::Bool(false))
            }
            Some(b'n') => {
                self.literal(b"null")?;
                Ok(Value::Null)
            }
            Some(c) if c == b'-' || c.is_ascii_digit() => self.number(),
            Some(c) => Err(format!("意外的字符 '{}'（位置 {}）", c as char, self.i)),
            None => Err("JSON 意外结束".into()),
        }
    }

    fn literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.s[self.i..].starts_with(lit) {
            self.i += lit.len();
            Ok(())
        } else {
            Err(format!("无效的字面量（位置 {}）", self.i))
        }
    }

    fn object(&mut self) -> Result<Value, String> {
        self.expect(b'{')?;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.i += 1;
            return Ok(Value::Object(map));
        }
        loop {
            self.skip_ws();
            let key = self.string()?;
            self.skip_ws();
            self.expect(b':')?;
            let val = self.value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b'}') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(format!("对象里期望 ',' 或 '}}'（位置 {}）", self.i)),
            }
        }
        Ok(Value::Object(map))
    }

    fn array(&mut self) -> Result<Value, String> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.i += 1;
            return Ok(Value::Array(items));
        }
        loop {
            items.push(self.value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.i += 1;
                }
                Some(b']') => {
                    self.i += 1;
                    break;
                }
                _ => return Err(format!("数组里期望 ',' 或 ']'（位置 {}）", self.i)),
            }
        }
        Ok(Value::Array(items))
    }

    fn string(&mut self) -> Result<String, String> {
        self.expect(b'"')?;
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err("字符串未闭合".into());
            };
            match c {
                b'"' => {
                    self.i += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.i += 1;
                    let Some(e) = self.peek() else {
                        return Err("转义序列未完成".into());
                    };
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'u' => {
                            let cp = self.hex4()?;
                            // 代理对：高位后面必须跟低位
                            if (0xD800..0xDC00).contains(&cp) {
                                if self.peek() == Some(b'\\') {
                                    self.i += 1;
                                    if self.peek() == Some(b'u') {
                                        self.i += 1;
                                        let lo = self.hex4()?;
                                        if (0xDC00..0xE000).contains(&lo) {
                                            let full =
                                                0x10000 + ((cp - 0xD800) << 10) + (lo - 0xDC00);
                                            if let Some(ch) = char::from_u32(full) {
                                                out.push(ch);
                                                continue;
                                            }
                                        }
                                        out.push('\u{FFFD}');
                                        continue;
                                    }
                                }
                                out.push('\u{FFFD}');
                            } else if let Some(ch) = char::from_u32(cp) {
                                out.push(ch);
                            } else {
                                out.push('\u{FFFD}');
                            }
                        }
                        other => {
                            return Err(format!("未知转义 \\{}", other as char));
                        }
                    }
                }
                _ => {
                    // 逐字节拷贝 UTF-8
                    let start = self.i;
                    while self.i < self.s.len() && self.s[self.i] != b'"' && self.s[self.i] != b'\\'
                    {
                        self.i += 1;
                    }
                    match std::str::from_utf8(&self.s[start..self.i]) {
                        Ok(s) => out.push_str(s),
                        Err(_) => return Err("字符串里有非法 UTF-8".into()),
                    }
                }
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, String> {
        if self.i + 4 > self.s.len() {
            return Err("\\u 转义不完整".into());
        }
        let mut v = 0u32;
        for _ in 0..4 {
            let c = self.s[self.i];
            let d = match c {
                b'0'..=b'9' => (c - b'0') as u32,
                b'a'..=b'f' => (c - b'a' + 10) as u32,
                b'A'..=b'F' => (c - b'A' + 10) as u32,
                _ => return Err("\\u 后面不是十六进制".into()),
            };
            v = v * 16 + d;
            self.i += 1;
        }
        Ok(v)
    }

    fn number(&mut self) -> Result<Value, String> {
        let start = self.i;
        if self.peek() == Some(b'-') {
            self.i += 1;
        }
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() || c == b'.' || c == b'e' || c == b'E' || c == b'+' || c == b'-' {
                self.i += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.s[start..self.i]).map_err(|_| "数字不是 UTF-8")?;
        s.parse::<f64>()
            .map(Value::Number)
            .map_err(|_| format!("无效数字: {s}"))
    }
}

/* ============================ 测试 ============================ */

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_object() {
        let v = parse(r#"{"a":1,"b":"x","c":true,"d":null}"#).unwrap();
        let o = v.as_object().unwrap();
        assert_eq!(o.get("a").and_then(|v| v.as_u64()), Some(1));
        assert_eq!(o.get("b").and_then(|v| v.as_str()), Some("x"));
        assert_eq!(o.get("c").and_then(|v| v.as_bool()), Some(true));
        assert!(matches!(o.get("d"), Some(Value::Null)));
    }

    #[test]
    fn parse_array() {
        let v = parse(r#"[1,2,3]"#).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 3);
    }

    #[test]
    fn parse_nested() {
        let v = parse(r#"{"a":[{"b":"c"}]}"#).unwrap();
        let a = v.as_object().unwrap().get("a").unwrap().as_array().unwrap();
        let b = a[0].as_object().unwrap().get("b").unwrap();
        assert_eq!(b.as_str(), Some("c"));
    }

    #[test]
    fn parse_escapes() {
        let v = parse(r#""a\nb\tc\"d\\e""#).unwrap();
        assert_eq!(v.as_str(), Some("a\nb\tc\"d\\e"));
    }

    #[test]
    fn parse_unicode_escape() {
        let v = parse(r#""\u4f60\u597d""#).unwrap();
        assert_eq!(v.as_str(), Some("你好"));
    }

    #[test]
    fn parse_surrogate_pair() {
        // U+1F600 = 😀
        let v = parse(r#""\ud83d\ude00""#).unwrap();
        assert_eq!(v.as_str(), Some("😀"));
    }

    #[test]
    fn parse_empty_containers() {
        assert_eq!(parse("{}").unwrap().as_object().unwrap().len(), 0);
        assert_eq!(parse("[]").unwrap().as_array().unwrap().len(), 0);
    }

    #[test]
    fn reject_trailing() {
        assert!(parse(r#"{"a":1} x"#).is_err());
    }

    #[test]
    fn reject_unclosed() {
        assert!(parse(r#"{"a":1"#).is_err());
        assert!(parse(r#""abc"#).is_err());
    }

    #[test]
    fn reject_bad_number() {
        assert!(parse(r#"{"a":1e}"#).is_err());
    }

    #[test]
    fn parse_windows_path() {
        // 站点根目录里常见反斜杠，必须能正确还原
        let v = parse(r#"{"root":"C:\\www\\site"}"#).unwrap();
        let o = v.as_object().unwrap();
        assert_eq!(o.get("root").and_then(|v| v.as_str()), Some(r"C:\www\site"));
    }
}
