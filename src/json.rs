use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::Path;

pub fn escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn fmt_f64(v: f64) -> Result<String, &'static str> {
    if !v.is_finite() {
        return Err("non-finite float in JSON output");
    }
    let normalized = if v == 0.0 { 0.0 } else { v };
    Ok(format!("{normalized:.4}"))
}

pub fn write_rejected(path: &Path, reason: &str) -> io::Result<()> {
    let json = format!(
        "{{\"status\":\"rejected\",\"reason\":{}}}\n",
        escape_str(reason)
    );
    write_utf8(path, &json)
}

#[allow(clippy::too_many_arguments)]
pub fn write_probe_ok(
    path: &Path,
    width: u32,
    height: u32,
    frames: usize,
    delays_ms: &[u32],
    first_ms: f64,
    decode_ms: f64,
    hashes: &[String],
) -> io::Result<()> {
    let first_s = fmt_f64(first_ms).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let decode_s = fmt_f64(decode_ms).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut out = String::with_capacity(256 + delays_ms.len() * 6 + hashes.len() * 20);
    let _ = write!(
        out,
        "{{\"status\":\"ok\",\"width\":{width},\"height\":{height},\"frames\":{frames},\"delays_ms\":["
    );
    for (i, d) in delays_ms.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{d}");
    }
    let _ = write!(
        out,
        "],\"first_ms\":{first_s},\"decode_ms\":{decode_s},\"hashes\":["
    );
    for (i, h) in hashes.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&escape_str(h));
    }
    out.push_str("]}\n");
    write_utf8(path, &out)
}

pub fn write_live_ok(
    path: &Path,
    ready_ms: f64,
    elapsed_ms: f64,
    ticks: u64,
    intervals_ms: &[f64],
    desktop_frames: u64,
    cursor_frames: u64,
) -> io::Result<()> {
    let ready_s = fmt_f64(ready_ms).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let elapsed_s =
        fmt_f64(elapsed_ms).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    let mut out = String::with_capacity(256 + intervals_ms.len() * 10);
    let _ = write!(
        out,
        "{{\"status\":\"ok\",\"ready_ms\":{ready_s},\"elapsed_ms\":{elapsed_s},\"ticks\":{ticks},\"intervals_ms\":["
    );
    for (i, &gap) in intervals_ms.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let s = fmt_f64(gap).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        out.push_str(&s);
    }
    let _ = writeln!(
        out,
        "],\"desktop_frames\":{desktop_frames},\"cursor_frames\":{cursor_frames}}}"
    );
    write_utf8(path, &out)
}

fn write_utf8(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(path, content.as_bytes())
}
