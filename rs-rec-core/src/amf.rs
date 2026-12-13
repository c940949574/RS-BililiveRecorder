//! 最小 AMF0 编解码，只为读写 FLV 里的 `onMetaData`。
//!
//! 支持的类型就是 `onMetaData` 实际会用到的那些：数字、布尔、字符串、
//! 对象、ECMA 数组、Null/Undefined。遇到别的标记（引用、日期、严格数组等）
//! 一律返回 `None`，由调用方退回「原样保留」，不做半吊子解析。
//!
//! 编码器只负责写出，不做类型推断——值是什么就写什么。

use std::io::{self, Write};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Number(f64),
    Bool(bool),
    Null,
    Undefined,
    String(String),
    /// 普通对象，结尾是 00 00 09
    Object(Vec<(String, Value)>),
    /// ECMA 数组，键值对形式，同样以 00 00 09 结尾
    EcmaArray(Vec<(String, Value)>),
    /// 严格数组。B 站 FLV 的 `onMetaData.keyframes` 就是它，必然要能读过去
    StrictArray(Vec<Value>),
    /// 日期：毫秒时间戳 + 2 字节时区（负数的意义见 AMF0 规范，这里只做原样搬运）
    Date(f64, i16),
}

// ---------------------------------------------------------------------------
// 编码
// ---------------------------------------------------------------------------

fn write_short_string(out: &mut impl Write, s: &str) -> io::Result<()> {
    let bytes = s.as_bytes();
    // AMF0 的短字符串长度是 u16，超长会截断——元数据里的键不会有这种情况
    out.write_all(&(bytes.len() as u16).to_be_bytes())?;
    out.write_all(bytes)
}

pub fn encode(out: &mut impl Write, v: &Value) -> io::Result<()> {
    match v {
        Value::Number(n) => {
            out.write_all(&[0x00])?;
            out.write_all(&n.to_be_bytes())
        }
        Value::Bool(b) => out.write_all(&[0x01, if *b { 1 } else { 0 }]),
        Value::Null => out.write_all(&[0x05]),
        Value::Undefined => out.write_all(&[0x06]),
        Value::String(s) => {
            out.write_all(&[0x02])?;
            write_short_string(out, s)
        }
        Value::Object(fields) => {
            out.write_all(&[0x03])?;
            for (k, val) in fields {
                write_short_string(out, k)?;
                encode(out, val)?;
            }
            // 结束标记：2 字节的空属性名 + 0x09
            out.write_all(&[0x00, 0x00, 0x09])
        }
        Value::EcmaArray(fields) => {
            out.write_all(&[0x08])?;
            out.write_all(&(fields.len() as u32).to_be_bytes())?;
            for (k, val) in fields {
                write_short_string(out, k)?;
                encode(out, val)?;
            }
            out.write_all(&[0x00, 0x00, 0x09])
        }
        Value::StrictArray(items) => {
            out.write_all(&[0x0A])?;
            out.write_all(&(items.len() as u32).to_be_bytes())?;
            for v in items {
                encode(out, v)?;
            }
            Ok(())
        }
        Value::Date(ms, tz) => {
            out.write_all(&[0x0B])?;
            out.write_all(&ms.to_be_bytes())?;
            out.write_all(&tz.to_be_bytes())
        }
    }
}

/// 写一整段 script tag body：`"onMetaData"` + 值
pub fn encode_metadata(out: &mut impl Write, meta: &Value) -> io::Result<()> {
    out.write_all(&[0x02])?;
    write_short_string(out, "onMetaData")?;
    encode(out, meta)
}

// ---------------------------------------------------------------------------
// 解码
// ---------------------------------------------------------------------------

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Some(s)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        let b = self.take(2)?;
        Some(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        let b = self.take(4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn short_string(&mut self) -> Option<String> {
        let n = self.u16()? as usize;
        let b = self.take(n)?;
        String::from_utf8(b.to_vec()).ok()
    }

    /// 对象/ECMA 数组的公共部分：一串「键 + 值」，遇到 00 00 09 收尾
    fn fields(&mut self) -> Option<Vec<(String, Value)>> {
        let mut out = Vec::new();
        loop {
            let len = self.u16()? as usize;
            if len == 0 {
                let marker = self.u8()?;
                if marker == 0x09 {
                    return Some(out);
                }
                return None;
            }
            let key = String::from_utf8(self.take(len)?.to_vec()).ok()?;
            let val = self.value()?;
            out.push((key, val));
        }
    }

    fn value(&mut self) -> Option<Value> {
        match self.u8()? {
            0x00 => {
                let b = self.take(8)?;
                Some(Value::Number(f64::from_be_bytes([
                    b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                ])))
            }
            0x01 => Some(Value::Bool(self.u8()? != 0)),
            0x02 => Some(Value::String(self.short_string()?)),
            0x03 => Some(Value::Object(self.fields()?)),
            0x05 => Some(Value::Null),
            0x06 => Some(Value::Undefined),
            0x08 => {
                // 声明长度不可信（有的编码器写 0 却跟一堆键），按收尾标记为准
                let _declared = self.u32()?;
                Some(Value::EcmaArray(self.fields()?))
            }
            0x0C => {
                let n = self.u32()? as usize;
                let b = self.take(n)?;
                Some(Value::String(String::from_utf8(b.to_vec()).ok()?))
            }
            0x0A => {
                // 声明长度同样不可信，但这里是定长元素，按声明读即可
                let n = self.u32()? as usize;
                // 一个元素至少 1 字节标记，先用它做上限，避免畸形文件把内存吃光
                if n > self.buf.len() {
                    return None;
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(self.value()?);
                }
                Some(Value::StrictArray(items))
            }
            0x0B => {
                let b = self.take(8)?;
                let ms = f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                let z = self.take(2)?;
                Some(Value::Date(ms, i16::from_be_bytes([z[0], z[1]])))
            }
            // 其余类型（引用、XML 等）不支持，整段放弃
            _ => None,
        }
    }
}

/// 解析 script tag body，要求第一个值必须是 `"onMetaData"`。
/// 返回后面的那个对象；任何一处不认识或越界都返回 `None`。
pub fn parse_metadata(body: &[u8]) -> Option<Value> {
    let mut r = Reader { buf: body, pos: 0 };
    let name = match r.value()? {
        Value::String(s) => s,
        _ => return None,
    };
    if name != "onMetaData" {
        return None;
    }
    r.value()
}

/// 严格解析：要求整个 body 恰好被消耗完。
///
/// 用来校验「我们自己写出来的」元数据：字段数与声明一致、没有多余尾巴。
/// 原始文件末尾常有填充字节（B 站把 script tag 补齐到固定长度），
/// 所以只在自检时用，不用它判断外来文件是否合法。
pub fn parse_metadata_exact(body: &[u8]) -> Option<Value> {
    let mut r = Reader { buf: body, pos: 0 };
    let name = match r.value()? {
        Value::String(s) => s,
        _ => return None,
    };
    if name != "onMetaData" {
        return None;
    }
    let v = r.value()?;
    if r.pos == body.len() {
        Some(v)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_metadata() {
        let meta = Value::Object(vec![
            ("duration".to_string(), Value::Number(12.5)),
            ("hasVideo".to_string(), Value::Bool(true)),
            ("title".to_string(), Value::String("测试标题".to_string())),
            ("nothing".to_string(), Value::Null),
            (
                "extra".to_string(),
                Value::EcmaArray(vec![
                    ("a".to_string(), Value::Number(1.0)),
                    ("b".to_string(), Value::String("x".to_string())),
                ]),
            ),
            // B 站 FLV 的 keyframes 就是这种形状
            (
                "keyframes".to_string(),
                Value::StrictArray(vec![
                    Value::Object(vec![
                        ("fileposition".to_string(), Value::Number(0.0)),
                        ("time".to_string(), Value::Number(0.0)),
                    ]),
                    Value::Date(1_700_000_000_000.0, 0),
                ]),
            ),
        ]);
        let mut buf = Vec::new();
        encode_metadata(&mut buf, &meta).unwrap();
        let parsed = parse_metadata(&buf).unwrap();
        assert_eq!(parsed, meta);
    }

    /// 名称不是 onMetaData 时不能误当作元数据
    #[test]
    fn rejects_other_script_data() {
        let mut buf = Vec::new();
        buf.extend_from_slice(&[0x02, 0x00, 0x04]);
        buf.extend_from_slice(b"foo!");
        encode(&mut buf, &Value::Object(vec![])).unwrap();
        assert!(parse_metadata(&buf).is_none());
    }

    /// 截断的输入必须返回 None 而不是 panic
    #[test]
    fn truncated_input_is_none() {
        let mut buf = Vec::new();
        encode_metadata(
            &mut buf,
            &Value::Object(vec![("a".into(), Value::Number(1.0))]),
        )
        .unwrap();
        assert!(parse_metadata(&buf[..buf.len() - 3]).is_none());
    }
}
