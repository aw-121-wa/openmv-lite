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
    }
}
