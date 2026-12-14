/// Pure-Rust standard Base64 encoder (RFC 4648) with zero external crate dependencies.
pub fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((input.len() + 2) / 3 * 4);
    let mut chunks = input.chunks_exact(3);
    for c in &mut chunks {
        let n = ((c[0] as u32) << 16) | ((c[1] as u32) << 8) | (c[2] as u32);
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        out.push(TABLE[(n & 0x3F) as usize] as char);
    }
    let rem = chunks.remainder();
    match rem.len() {
        1 => {
            let n = (rem[0] as u32) << 16;
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        2 => {
            let n = ((rem[0] as u32) << 16) | ((rem[1] as u32) << 8);
            out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        _ => {}
    }
    out
}

/// Pure-Rust standard Base64 decoder (ignores whitespace/newlines).
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return Err(format!("invalid base64 byte: 0x{b:02X}")),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xFF) as u8);
        }
    }
    Ok(out)
}

/// Lightweight pipe-separated pattern matcher (e.g. `"Traceback|Error|SyntaxError"`).
/// Avoids pulling in the heavy `regex` crate while supporting multi-token matching.
pub fn matches_pipe_pattern(text: &str, pattern: &str) -> bool {
    if pattern.is_empty() {
        return false;
    }
    for token in pattern.split('|') {
        let t = token.trim();
        if !t.is_empty() && text.contains(t) {
            return true;
        }
    }
    false
}

fn py_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out.push('\'');
    out
}

/// Build a MicroPython probe script to list files and free space on onboard Flash/SD.
pub fn build_fs_list_script(dir: &str, req_id: u64) -> String {
    let d = py_escape_str(if dir.is_empty() { "/" } else { dir });
    format!(
        r#"import os, ujson
_d = {d}
_entries = []
try:
    for _item in os.ilistdir(_d):
        _name = _item[0]
        _is_dir = (_item[1] == 0x4000)
        _size = _item[3] if len(_item) > 3 else 0
        _entries.append({{"name": _name, "is_dir": _is_dir, "size": _size}})
except Exception as _e:
    print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps({{"ok": False, "error": str(_e)}}) + "<<OMVFS_END:{req_id}>>")
else:
    _free = None
    _total = None
    try:
        _st = os.statvfs(_d)
        _total = _st[0] * _st[2]
        _free = _st[0] * _st[3]
    except Exception:
        pass
    print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps({{"ok": True, "dir": _d, "free_bytes": _free, "total_bytes": _total, "entries": _entries}}) + "<<OMVFS_END:{req_id}>>")
"#
    )
}

/// Build a MicroPython probe script to read an onboard file as base64.
pub fn build_fs_read_script(path: &str, max_bytes: usize, req_id: u64) -> String {
    let p = py_escape_str(path);
    format!(
        r#"import ubinascii, ujson
_p = {p}
try:
    with open(_p, 'rb') as _f:
        _data = _f.read({max_bytes})
        _more = len(_f.read(1)) > 0
    _b64 = ubinascii.b2a_base64(_data).decode('ascii').strip()
    print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps({{"ok": True, "path": _p, "size": len(_data), "truncated": _more, "content_b64": _b64}}) + "<<OMVFS_END:{req_id}>>")
except Exception as _e:
    print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps({{"ok": False, "path": _p, "error": str(_e)}}) + "<<OMVFS_END:{req_id}>>")
"#
    )
}

/// Build a MicroPython probe script to write arbitrary bytes to an onboard file.
pub fn build_fs_write_script(path: &str, data: &[u8], req_id: u64) -> String {
    let p = py_escape_str(path);
    let b64 = base64_encode(data);
    let mut py = String::with_capacity(b64.len() + 360);
    py.push_str("import ubinascii, os, ujson\n");
    py.push_str(&format!("_p = {p}\n"));
    py.push_str("_b64 = (\n");
    for chunk in b64.as_bytes().chunks(76) {
        py.push_str("    b\"");
        py.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        py.push_str("\"\n");
    }
    py.push_str(")\n");
    py.push_str("try:\n");
    py.push_str("    _data = ubinascii.a2b_base64(_b64)\n");
    py.push_str("    with open(_p, 'wb') as _f:\n");
    py.push_str("        _f.write(_data)\n");
    py.push_str("    try:\n        os.sync()\n    except Exception:\n        pass\n");
    py.push_str(&format!(
        "    print(\"<<OMVFS_BEGIN:{req_id}>>\" + ujson.dumps({{\"ok\": True, \"path\": _p, \"bytes\": len(_data)}}) + \"<<OMVFS_END:{req_id}>>\")\n"
    ));
    py.push_str("except Exception as _e:\n");
    py.push_str(&format!(
        "    print(\"<<OMVFS_BEGIN:{req_id}>>\" + ujson.dumps({{\"ok\": False, \"path\": _p, \"error\": str(_e)}}) + \"<<OMVFS_END:{req_id}>>\")\n"
    ));
    py
}

/// Build a MicroPython probe script to delete an onboard file.
pub fn build_fs_delete_script(path: &str, req_id: u64) -> String {
    let p = py_escape_str(path);
    format!(
        r#"import os, ujson
_p = {p}
try:
    os.remove(_p)
    try:
        os.sync()
    except Exception:
        pass
    print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps({{"ok": True, "path": _p}}) + "<<OMVFS_END:{req_id}>>")
except Exception as _e:
    print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps({{"ok": False, "path": _p, "error": str(_e)}}) + "<<OMVFS_END:{req_id}>>")
"#
    )
}

/// Extract JSON payload between `<<OMVFS_BEGIN:id>>` and `<<OMVFS_END:id>>` from device log lines.
pub fn extract_fs_probe_json(logs: &[String], req_id: u64) -> Option<String> {
    let start_tag = format!("<<OMVFS_BEGIN:{req_id}>>");
    let end_tag = format!("<<OMVFS_END:{req_id}>>");
    let joined = logs.join("");
    let s = joined.find(&start_tag)? + start_tag.len();
    let rest = &joined[s..];
    let e = rest.find(&end_tag)?;
    Some(rest[..e].to_owned())
}

/// Build a MicroPython probe script to inspect board hardware, MicroPython version, free RAM, and API modules.
pub fn build_device_probe_script(req_id: u64) -> String {
    format!(
        r#"import sys, os, gc, ujson
gc.collect()
def _has(m):
    try:
        __import__(m)
        return True
    except Exception:
        return False
_u = os.uname()
_info = {{
    "ok": True,
    "machine": _u.machine,
    "sysname": _u.sysname,
    "release": _u.release,
    "version": _u.version,
    "mem_free": gc.mem_free(),
    "mem_alloc": gc.mem_alloc(),
    "has_csi": _has("csi"),
    "has_sensor": _has("sensor"),
    "has_ml": _has("ml"),
    "has_tf": _has("tf"),
    "has_network": _has("network")
}}
print("<<OMVFS_BEGIN:{req_id}>>" + ujson.dumps(_info) + "<<OMVFS_END:{req_id}>>")
"#
    )
}

/// Build a self-contained MicroPython script that atomically writes `script` into `/main.py` on Flash.
pub fn build_flash_deploy_script(script: &str, auto_reset: bool) -> String {
    let b64 = base64_encode(script.as_bytes());
    let mut py = String::with_capacity(b64.len() + 320);
    py.push_str("import ubinascii, os\n");
    py.push_str("_b64 = (\n");
    for chunk in b64.as_bytes().chunks(76) {
        py.push_str("    b\"");
        py.push_str(std::str::from_utf8(chunk).unwrap_or(""));
        py.push_str("\"\n");
    }
    py.push_str(")\n");
    py.push_str("_data = ubinascii.a2b_base64(_b64)\n");
    py.push_str("with open('/main.py', 'wb') as _f:\n");
    py.push_str("    _f.write(_data)\n");
    py.push_str("try:\n    os.sync()\nexcept Exception:\n    pass\n");
    py.push_str("print('[DEPLOY_OK]', len(_data), 'bytes written to /main.py')\n");
    if auto_reset {
        py.push_str("import time, machine\ntime.sleep_ms(120)\nmachine.reset()\n");
    }
    py
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"OpenMV"), "T3Blbk1W");
        assert_eq!(base64_decode("T3Blbk1W").unwrap(), b"OpenMV");
        assert!(matches_pipe_pattern("SyntaxError: invalid", "Traceback|Error"));
        assert!(!matches_pipe_pattern("FPS: 42.1", "Traceback|Error"));
        let logs = vec![
            "boot".to_owned(),
            "<<OMVFS_BEGIN:7>>{\"ok\":true}<<OMVFS_END:7>>".to_owned(),
        ];
        assert_eq!(extract_fs_probe_json(&logs, 7).as_deref(), Some("{\"ok\":true}"));
    }
}
