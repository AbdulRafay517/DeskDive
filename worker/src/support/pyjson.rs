//! JSON text exactly as Python's json.dumps writes it: the models read tool results in this form.

use std::io::{self, Write};

use serde::Serialize;
use serde_json::ser::{Formatter, Serializer};
use serde_json::Value;

struct PythonFormat {
    compact: bool, // separators=(",", ":")
    ascii: bool,   // ensure_ascii
}

impl PythonFormat {
    fn separator(&self, out: &mut (impl Write + ?Sized), first: bool) -> io::Result<()> {
        match (first, self.compact) {
            (true, _) => Ok(()),
            (false, true) => out.write_all(b","),
            (false, false) => out.write_all(b", "),
        }
    }
}

impl Formatter for PythonFormat {
    fn begin_array_value<W: ?Sized + Write>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
        self.separator(out, first)
    }

    fn begin_object_key<W: ?Sized + Write>(&mut self, out: &mut W, first: bool) -> io::Result<()> {
        self.separator(out, first)
    }

    fn begin_object_value<W: ?Sized + Write>(&mut self, out: &mut W) -> io::Result<()> {
        out.write_all(if self.compact { b":" } else { b": " })
    }

    fn write_string_fragment<W: ?Sized + Write>(&mut self, out: &mut W, fragment: &str) -> io::Result<()> {
        if !self.ascii {
            return out.write_all(fragment.as_bytes());
        }
        for c in fragment.chars() {
            if (' '..='~').contains(&c) {
                out.write_all(&[c as u8])?;
            } else {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    write!(out, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}

fn write(value: &Value, format: PythonFormat) -> String {
    let mut out = Vec::new();
    let written = value.serialize(&mut Serializer::with_formatter(&mut out, format));
    debug_assert!(written.is_ok()); // a Value always serialises, and a Vec takes every write
    String::from_utf8_lossy(&out).into_owned()
}

/// json.dumps(value)
pub fn dumps(value: &Value) -> String {
    write(value, PythonFormat { compact: false, ascii: true })
}

/// json.dumps(value, ensure_ascii=False)
pub fn dumps_unicode(value: &Value) -> String {
    write(value, PythonFormat { compact: false, ascii: false })
}

/// json.dumps(value, separators=(",", ":"))
pub fn dumps_compact(value: &Value) -> String {
    write(value, PythonFormat { compact: true, ascii: true })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn writes_what_python_writes() {
        let value = json!({"b": [1, 2.5, null, true], "a": "h\u{e9}\n\"\u{1f600}\u{7f}\u{1f}", "e": {}});
        assert_eq!(dumps(&value), r#"{"b": [1, 2.5, null, true], "a": "h\u00e9\n\"\ud83d\ude00\u007f\u001f", "e": {}}"#);
        assert_eq!(dumps_unicode(&json!(["h\u{e9}", 1])), "[\"h\u{e9}\", 1]");
        assert_eq!(dumps_compact(&json!({"a": [1, 2]})), r#"{"a":[1,2]}"#);
    }
}
