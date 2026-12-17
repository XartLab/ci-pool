//! Keep any supervisor commands read alongside the first line of stdin.
use super::{io, LineBuf};

pub(super) fn read_jit() -> Result<(String, LineBuf), String> {
    let mut buf = Vec::new();
    let mut commands = LineBuf { buf: Vec::new() };
    let mut chunk = [0u8; 4096];
    loop {
        let n = super::read_fd(0, &mut chunk);
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("read stdin: {e}"));
        }
        if n == 0 {
            break;
        }
        let bytes = &chunk[..n as usize];
        if let Some(p) = bytes.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&bytes[..p]);
            commands.buf.extend_from_slice(&bytes[p + 1..]);
            break;
        }
        buf.extend_from_slice(bytes);
        if buf.len() > 1 << 20 {
            return Err("jit config too large".into());
        }
    }
    let s = String::from_utf8(buf).map_err(|e| e.to_string())?.trim().to_string();
    if s.is_empty() { Err("empty jit config".into()) } else { Ok((s, commands)) }
}
