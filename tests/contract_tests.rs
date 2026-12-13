use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gif::{DisposalMethod, Encoder, Frame, Repeat};

use gifwalker::gif_decode::{
    compute_frame_hashes, compute_frame_hashes_reader, decode_scaled, decode_scaled_reader,
    fnv1a64_rgba, normalize_delay_ms, target_dimensions, DecodeError,
};
use gifwalker::runner::{
    triangle_wave_pos, CursorPacer, DesktopWalker, CURSOR_ACTIVE_PERIOD, CURSOR_IDLE_PERIOD,
    CURSOR_STATIONARY_GRACE,
};
use gifwalker::scale::{mirror_bgra_horizontal, Resampler};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "gifwalker-contract-test-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&path);
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

/// Builds a synthetic 4x4 4-frame GIF exercising partial frames, transparency,
/// Keep, Background, and Previous disposal methods, and <=10ms delay clamping.
fn write_synthetic_disposal_gif_to<W: Write>(writer: W) -> Vec<Vec<u8>> {
    // Palette: 0=red, 1=green, 2=blue, 3=transparent
    let palette: [u8; 12] = [255, 0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0];
    let mut enc = Encoder::new(writer, 4, 4, &palette).expect("encoder");
    enc.set_repeat(Repeat::Infinite).expect("repeat");

    // Frame 0: full 4x4 red, Keep, delay 0 (<=10ms -> 100ms)
    let mut f0 = Frame::from_indexed_pixels(4, 4, vec![0u8; 16], Some(3));
    f0.dispose = DisposalMethod::Keep;
    f0.delay = 0;
    enc.write_frame(&f0).expect("f0");

    // Frame 1: 2x2 green at (1,1) with pixel (1,1) transparent, Background, delay 1 (10ms -> 100ms)
    let mut f1 = Frame::from_indexed_pixels(2, 2, vec![3, 1, 1, 1], Some(3));
    f1.left = 1;
    f1.top = 1;
    f1.dispose = DisposalMethod::Background;
    f1.delay = 1;
    enc.write_frame(&f1).expect("f1");

    // Frame 2: 2x2 blue at (2,2), Previous, delay 5 (50ms)
    let mut f2 = Frame::from_indexed_pixels(2, 2, vec![2, 2, 2, 2], Some(3));
    f2.left = 2;
    f2.top = 2;
    f2.dispose = DisposalMethod::Previous;
    f2.delay = 5;
    enc.write_frame(&f2).expect("f2");

    // Frame 3: 1x1 green at (0,0), Keep, delay 8 (80ms)
    let mut f3 = Frame::from_indexed_pixels(1, 1, vec![1], Some(3));
    f3.left = 0;
    f3.top = 0;
    f3.dispose = DisposalMethod::Keep;
    f3.delay = 8;
    enc.write_frame(&f3).expect("f3");
    drop(enc);

    // Independently construct expected full 4x4 composited RGBA frames
    let red = [255u8, 0, 0, 255];
    let green = [0u8, 255, 0, 255];
    let blue = [0u8, 0, 255, 255];
    let clear = [0u8, 0, 0, 0];

    let set_px = |buf: &mut [u8], x: usize, y: usize, px: [u8; 4]| {
        let i = (y * 4 + x) * 4;
        buf[i..i + 4].copy_from_slice(&px);
    };

    // Expected F0: all red
    let mut e0 = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..4 {
            set_px(&mut e0, x, y, red);
        }
    }

    // Expected F1: F0 + green at (2,1),(1,2),(2,2); (1,1) stays red (transparent in F1)
    let mut e1 = e0.clone();
    set_px(&mut e1, 2, 1, green);
    set_px(&mut e1, 1, 2, green);
    set_px(&mut e1, 2, 2, green);

    // After F1 Background disposal, (1..3, 1..3) is cleared to transparent
    let mut after_f1 = e1.clone();
    for y in 1..3 {
        for x in 1..3 {
            set_px(&mut after_f1, x, y, clear);
        }
    }

    // Expected F2: after_f1 + 2x2 blue at (2..4, 2..4)
    let mut e2 = after_f1.clone();
    for y in 2..4 {
        for x in 2..4 {
            set_px(&mut e2, x, y, blue);
        }
    }

    // After F2 Previous disposal, canvas reverts to after_f1
    // Expected F3: after_f1 + green at (0,0)
    let mut e3 = after_f1;
    set_px(&mut e3, 0, 0, green);

    vec![e0, e1, e2, e3]
}

fn write_synthetic_disposal_gif(path: &Path) -> Vec<Vec<u8>> {
    let file = File::create(path).expect("create gif");
    write_synthetic_disposal_gif_to(file)
}

fn write_synthetic_anim_gif(path: &Path, w: u16, h: u16, frames: usize, delay_cs: u16) {
    let palette: [u8; 12] = [240, 40, 40, 40, 220, 80, 60, 120, 240, 0, 0, 0];
    let file = File::create(path).expect("create anim gif");
    let mut enc = Encoder::new(file, w, h, &palette).expect("encoder");
    enc.set_repeat(Repeat::Infinite).expect("repeat");
    for i in 0..frames {
        let color = (i % 3) as u8;
        let mut pixels = vec![3u8; (w as usize) * (h as usize)];
        for y in 2..(h as usize).saturating_sub(2) {
            for x in 2..(w as usize).saturating_sub(2) {
                pixels[y * (w as usize) + x] = color;
            }
        }
        let mut f = Frame::from_indexed_pixels(w, h, pixels, Some(3));
        f.delay = delay_cs;
        f.dispose = DisposalMethod::Background;
        enc.write_frame(&f).expect("write frame");
    }
}

#[test]
fn test_delay_and_dimensions() {
    assert_eq!(normalize_delay_ms(0), 100);
    assert_eq!(normalize_delay_ms(1), 100);
    assert_eq!(normalize_delay_ms(2), 20);
    assert_eq!(normalize_delay_ms(5), 50);
    assert_eq!(target_dimensions(1280, 720, 260), (462, 260));
    assert_eq!(target_dimensions(1280, 720, 64), (114, 64));
}

#[test]
fn test_disposal_compositing_and_hashes() {
    let dir = TempDir::new("disposal");
    let gif_path = dir.join("disposal.gif");
    let expected = write_synthetic_disposal_gif(&gif_path);

    let decoded = decode_scaled(&gif_path, 4).expect("decode");
    assert_eq!(decoded.orig_width, 4);
    assert_eq!(decoded.orig_height, 4);
    assert_eq!(decoded.frames.len(), 4);
    let delays: Vec<u32> = decoded.frames.iter().map(|f| f.delay_ms).collect();
    assert_eq!(delays, vec![100, 100, 50, 80]);

    let hashes = compute_frame_hashes(&gif_path).expect("hashes");
    let expected_hashes: Vec<String> = expected
        .iter()
        .map(|rgba| format!("{:016x}", fnv1a64_rgba(rgba)))
        .collect();
    assert_eq!(hashes, expected_hashes);
}

#[test]
fn test_missing_trailer_accepted_and_truncated_rejected() {
    let mut gif_bytes = Vec::new();
    let expected = write_synthetic_disposal_gif_to(&mut gif_bytes);
    assert!(gif_bytes.len() > 16);
    assert_eq!(gif_bytes[gif_bytes.len() - 1], 0x3B);
    assert_eq!(gif_bytes[gif_bytes.len() - 2], 0x00);

    let expected_hashes: Vec<String> = expected
        .iter()
        .map(|rgba| format!("{:016x}", fnv1a64_rgba(rgba)))
        .collect();

    // Strip only the final 0x3B trailer in memory after the complete 0x00 terminator
    let without_trailer = &gif_bytes[..gif_bytes.len() - 1];
    let decoded = decode_scaled_reader(Cursor::new(without_trailer), 4)
        .expect("missing final trailer should decode");
    assert_eq!(decoded.orig_width, 4);
    assert_eq!(decoded.orig_height, 4);
    assert_eq!(decoded.frames.len(), 4);
    let delays: Vec<u32> = decoded.frames.iter().map(|f| f.delay_ms).collect();
    assert_eq!(delays, vec![100, 100, 50, 80]);

    let hashes = compute_frame_hashes_reader(Cursor::new(without_trailer))
        .expect("missing final trailer should hash");
    assert_eq!(hashes, expected_hashes);

    // Reject missing sub-block terminator (0x00)
    let missing_terminator = &gif_bytes[..gif_bytes.len() - 2];
    assert!(matches!(
        decode_scaled_reader(Cursor::new(missing_terminator), 4),
        Err(DecodeError::Rejected(_))
    ));
    assert!(matches!(
        compute_frame_hashes_reader(Cursor::new(missing_terminator)),
        Err(DecodeError::Rejected(_))
    ));

    // Reject truncated image sub-block payload
    let truncated_payload = &gif_bytes[..gif_bytes.len() - 5];
    assert!(matches!(
        decode_scaled_reader(Cursor::new(truncated_payload), 4),
        Err(DecodeError::Rejected(_))
    ));
    assert!(matches!(
        compute_frame_hashes_reader(Cursor::new(truncated_payload)),
        Err(DecodeError::Rejected(_))
    ));

    // Reject complete final image followed by a trailing complete extension + EOF (no trailer)
    let mut with_trailing_gce = without_trailer.to_vec();
    with_trailing_gce.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x05, 0x00, 0x00, 0x00]);
    assert!(matches!(
        decode_scaled_reader(Cursor::new(&with_trailing_gce), 4),
        Err(DecodeError::Rejected(_))
    ));
    assert!(matches!(
        compute_frame_hashes_reader(Cursor::new(&with_trailing_gce)),
        Err(DecodeError::Rejected(_))
    ));

    // Reject header-only stream without any image block or trailer
    let header_only: [u8; 13] = [
        b'G', b'I', b'F', b'8', b'9', b'a', 0x04, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00,
    ];
    assert!(matches!(
        decode_scaled_reader(Cursor::new(&header_only), 4),
        Err(DecodeError::Rejected(_))
    ));
    assert!(matches!(
        compute_frame_hashes_reader(Cursor::new(&header_only)),
        Err(DecodeError::Rejected(_))
    ));
}

#[test]
fn test_cursor_pacer_policy() {
    let t0 = Instant::now();
    let mut pacer = CursorPacer::new(t0, 100, 200);
    assert!(!pacer.is_idle());

    // Stationary within 150ms grace stays at 240 Hz
    let d1 = pacer.next_interval(t0 + Duration::from_millis(50), 100, 200, None);
    assert_eq!(d1, CURSOR_ACTIVE_PERIOD);
    assert!(!pacer.is_idle());

    let d2 = pacer.next_interval(t0 + Duration::from_millis(149), 100, 200, None);
    assert_eq!(d2, CURSOR_ACTIVE_PERIOD);
    assert!(!pacer.is_idle());

    // Stationary >= 150ms settles into ~30 Hz when no earlier GIF frame is due
    let t_idle = t0 + CURSOR_STATIONARY_GRACE;
    let d3 = pacer.next_interval(t_idle, 100, 200, None);
    assert_eq!(d3, CURSOR_IDLE_PERIOD);
    assert!(pacer.is_idle());

    // Earlier wake when GIF frame is due within idle window
    let d4 = pacer.next_interval(
        t_idle + Duration::from_millis(10),
        100,
        200,
        Some(t_idle + Duration::from_millis(22)),
    );
    assert_eq!(d4, Duration::from_millis(12));
    assert!(pacer.is_idle());

    // Very near GIF frame clamps to active period; distant GIF frame clamps to idle period
    let d5 = pacer.next_interval(
        t_idle + Duration::from_millis(20),
        100,
        200,
        Some(t_idle + Duration::from_millis(22)),
    );
    assert_eq!(d5, CURSOR_ACTIVE_PERIOD);
    let d6 = pacer.next_interval(
        t_idle + Duration::from_millis(30),
        100,
        200,
        Some(t_idle + Duration::from_millis(100)),
    );
    assert_eq!(d6, CURSOR_IDLE_PERIOD);

    // Position change immediately returns to 240 Hz and resets stationary grace
    let t_move = t_idle + Duration::from_millis(40);
    let d7 = pacer.next_interval(t_move, 101, 200, None);
    assert_eq!(d7, CURSOR_ACTIVE_PERIOD);
    assert!(!pacer.is_idle());

    let d8 = pacer.next_interval(t_move + Duration::from_millis(100), 101, 200, None);
    assert_eq!(d8, CURSOR_ACTIVE_PERIOD);
    assert!(!pacer.is_idle());
}

#[test]
fn test_premultiplied_downscale_and_mirror() {
    // 4x4 checkerboard of opaque red and transparent -> downscaled to 2x2
    let mut src = vec![0u8; 4 * 4 * 4];
    for y in 0..4 {
        for x in 0..4 {
            if (x + y) % 2 == 0 {
                let i = (y * 4 + x) * 4;
                src[i..i + 4].copy_from_slice(&[200, 100, 50, 255]);
            }
        }
    }
    let mut resampler = Resampler::new(4, 4, 2, 2);
    let bgra = resampler.resample_rgba_to_premul_bgra(&src);
    assert_eq!(bgra.len(), 2 * 2 * 4);
    for px in bgra.as_chunks::<4>().0 {
        assert!(px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3]);
        assert!(
            px[3] >= 126 && px[3] <= 129,
            "expected ~50% alpha, got {}",
            px[3]
        );
    }

    let mut mirrored = vec![0u8; bgra.len()];
    let sample = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    mirror_bgra_horizontal(&sample, &mut mirrored, 2, 2);
    assert_eq!(
        mirrored,
        vec![5, 6, 7, 8, 1, 2, 3, 4, 13, 14, 15, 16, 9, 10, 11, 12]
    );
}

#[test]
fn test_walker_bounce_and_triangle_wave() {
    let mut w = DesktopWalker::new(0.0, 100.0, 60.0);
    w.advance(1.0);
    assert!((w.x - 60.0).abs() < 1e-6);
    assert!(!w.mirrored);
    w.advance(1.0); // 120 -> bounces to 80
    assert!((w.x - 80.0).abs() < 1e-6);
    assert!(w.mirrored);
    w.advance(2.0); // 80 - 120 = -40 -> bounces to 40
    assert!((w.x - 40.0).abs() < 1e-6);
    assert!(!w.mirrored);

    assert!((triangle_wave_pos(0.0, 600.0, 300.0) - 0.0).abs() < 1e-6);
    assert!((triangle_wave_pos(0.25, 600.0, 300.0) - 150.0).abs() < 1e-6);
    assert!((triangle_wave_pos(0.5, 600.0, 300.0) - 300.0).abs() < 1e-6);
    assert!((triangle_wave_pos(0.75, 600.0, 300.0) - 150.0).abs() < 1e-6);
    assert!((triangle_wave_pos(1.0, 600.0, 300.0) - 0.0).abs() < 1e-6);
}

#[test]
fn test_cli_probe_ok_no_hash_and_rejected() {
    let exe = env!("CARGO_BIN_EXE_GifWalker");
    let dir = TempDir::new("cli-probe");
    let gif_path = dir.join("sample.gif");
    let expected = write_synthetic_disposal_gif(&gif_path);

    // 1. --probe with hashes
    let out1 = dir.join("probe.json");
    let status = Command::new(exe)
        .args([
            "--probe",
            gif_path.to_str().unwrap(),
            out1.to_str().unwrap(),
        ])
        .status()
        .expect("run probe");
    assert_eq!(status.code(), Some(0));
    let txt1 = fs::read_to_string(&out1).expect("read probe json");
    assert!(txt1.contains("\"status\":\"ok\""));
    assert!(txt1.contains("\"width\":4"));
    assert!(txt1.contains("\"height\":4"));
    assert!(txt1.contains("\"frames\":4"));
    assert!(txt1.contains("\"delays_ms\":[100,100,50,80]"));
    let h0 = format!("{:016x}", fnv1a64_rgba(&expected[0]));
    assert!(txt1.contains(&h0));

    // 2. --probe with --no-hash
    let out2 = dir.join("probe_nohash.json");
    let status = Command::new(exe)
        .args([
            "--probe",
            gif_path.to_str().unwrap(),
            out2.to_str().unwrap(),
            "--no-hash",
        ])
        .status()
        .expect("run probe --no-hash");
    assert_eq!(status.code(), Some(0));
    let txt2 = fs::read_to_string(&out2).expect("read nohash json");
    assert!(txt2.contains("\"hashes\":[]"));

    // 3. --probe on corrupt file -> exit 0 + status rejected
    let bad = dir.join("bad.gif");
    fs::write(&bad, b"not a valid gif").expect("write bad");
    let out3 = dir.join("bad.json");
    let status = Command::new(exe)
        .args(["--probe", bad.to_str().unwrap(), out3.to_str().unwrap()])
        .status()
        .expect("run probe bad");
    assert_eq!(status.code(), Some(0));
    let txt3 = fs::read_to_string(&out3).expect("read bad json");
    assert!(txt3.contains("\"status\":\"rejected\""));
    assert!(txt3.contains("\"reason\":"));

    // 4. --probe on oversized canvas (10000x10000 header) -> exit 0 + status rejected
    let huge = dir.join("huge.gif");
    let huge_header: [u8; 14] = [
        b'G', b'I', b'F', b'8', b'9', b'a', 0x10, 0x27, 0x10, 0x27, 0x00, 0x00, 0x00, 0x3b,
    ];
    fs::write(&huge, huge_header).expect("write huge");
    let out4 = dir.join("huge.json");
    let status = Command::new(exe)
        .args(["--probe", huge.to_str().unwrap(), out4.to_str().unwrap()])
        .status()
        .expect("run probe huge");
    assert_eq!(status.code(), Some(0));
    let txt4 = fs::read_to_string(&out4).expect("read huge json");
    assert!(txt4.contains("\"status\":\"rejected\""));
}

fn extract_u64(json: &str, key: &str) -> u64 {
    let needle = format!("\"{key}\":");
    let start = json.find(&needle).expect("key") + needle.len();
    let rest = &json[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<u64>().expect("parse u64")
}

fn extract_f64_array(json: &str, key: &str) -> Vec<f64> {
    let needle = format!("\"{key}\":[");
    let start = json.find(&needle).expect("array key") + needle.len();
    let rest = &json[start..];
    let end = rest.find(']').expect("array end");
    let body = rest[..end].trim();
    if body.is_empty() {
        return Vec::new();
    }
    body.split(',')
        .map(|s| s.trim().parse::<f64>().expect("parse f64"))
        .collect()
}

#[test]
fn test_cli_live_offscreen_moving_and_idle() {
    let exe = env!("CARGO_BIN_EXE_GifWalker");
    let dir = TempDir::new("cli-live");
    let gif_path = dir.join("anim.gif");
    write_synthetic_anim_gif(&gif_path, 32, 32, 4, 4); // 40ms per frame

    let mut moving_ticks = 0u64;
    let mut idle_ticks = 0u64;
    let mut idle_intervals = Vec::new();

    for mode in ["moving", "idle"] {
        let out = dir.join(&format!("live_{mode}.json"));
        let status = Command::new(exe)
            .args([
                "--live",
                gif_path.to_str().unwrap(),
                out.to_str().unwrap(),
                "0.45",
                mode,
            ])
            .status()
            .expect("run live");
        assert_eq!(status.code(), Some(0), "live {mode} failed");
        let txt = fs::read_to_string(&out).expect("read live json");
        assert!(txt.contains("\"status\":\"ok\""), "json: {txt}");
        assert!(txt.contains("\"ready_ms\":"));
        assert!(txt.contains("\"elapsed_ms\":"));
        assert!(txt.contains("\"intervals_ms\":["));
        assert!(!txt.contains("NaN") && !txt.contains("inf"));

        let ticks = extract_u64(&txt, "ticks");
        let intervals = extract_f64_array(&txt, "intervals_ms");
        assert_eq!(
            intervals.len() as u64 + 1,
            ticks,
            "intervals len mismatch for {mode}: {txt}"
        );
        assert!(
            extract_u64(&txt, "desktop_frames") >= 2,
            "low desktop_frames: {txt}"
        );
        assert!(
            extract_u64(&txt, "cursor_frames") >= 2,
            "low cursor_frames: {txt}"
        );

        if mode == "moving" {
            assert!(ticks >= 60, "low moving ticks: {txt}");
            moving_ticks = ticks;
        } else {
            assert!(ticks >= 20, "low idle ticks: {txt}");
            idle_ticks = ticks;
            idle_intervals = intervals;
        }
    }

    assert!(
        idle_ticks < moving_ticks,
        "expected idle ticks ({idle_ticks}) < moving ticks ({moving_ticks})"
    );
    let max_idle_gap = idle_intervals.iter().copied().fold(0.0_f64, f64::max);
    assert!(
        max_idle_gap > 15.0,
        "expected settled idle gap > 15ms, got {max_idle_gap}ms ({idle_intervals:?})"
    );
}

#[test]
fn test_cli_preview_instance_isolation_and_self_test() {
    let exe = env!("CARGO_BIN_EXE_GifWalker");
    let dir = TempDir::new("cli-suite");

    // 1. Unknown CLI flag is rejected cleanly without signaling any running instance.
    let bad_flag_status = Command::new(exe)
        .args(["--unknown-flag"])
        .status()
        .expect("run unknown flag");
    assert_eq!(bad_flag_status.code(), Some(1));

    // Isolated named-instance verification (never touches Local\GifWalker).
    let pid = std::process::id();
    let ns_a = format!(r"Local\GifWalker-Contract-A-{pid}");
    let ns_b = format!(r"Local\GifWalker-Contract-B-{pid}");
    let _ = gifwalker::native::events();
    let inst_a = gifwalker::native::Instance::acquire_named(&ns_a, false)
        .expect("acquire ns A")
        .expect("primary ns A");
    let inst_b = gifwalker::native::Instance::acquire_named(&ns_b, false)
        .expect("acquire ns B")
        .expect("primary ns B");
    assert!(gifwalker::native::Instance::acquire_named(&ns_b, false)
        .expect("signal open ns B")
        .is_none());
    inst_a.poll_signals();
    assert!(gifwalker::native::events().is_empty());
    inst_b.poll_signals();
    assert_eq!(
        gifwalker::native::events(),
        vec![gifwalker::native::Event::Open]
    );
    assert!(gifwalker::native::Instance::acquire_named(&ns_b, true)
        .expect("signal quit ns B")
        .is_none());
    inst_a.poll_signals();
    assert!(gifwalker::native::events().is_empty());
    inst_b.poll_signals();
    assert_eq!(
        gifwalker::native::events(),
        vec![gifwalker::native::Event::Quit]
    );
    drop(inst_b);
    drop(inst_a);

    // 2. --preview [png path] writes valid desktop and cursor tab PNG captures hidden.
    let preview_png = dir.join("preview.png");
    let preview_cursor_png = dir.join("preview-cursor.png");
    let prev_status = Command::new(exe)
        .args(["--preview", preview_png.to_str().unwrap()])
        .status()
        .expect("run --preview");
    assert_eq!(prev_status.code(), Some(0));
    let d_png = fs::read(&preview_png).expect("read preview.png");
    let c_png = fs::read(&preview_cursor_png).expect("read preview-cursor.png");
    assert!(d_png.starts_with(b"\x89PNG\r\n\x1a\n") && d_png.len() > 2048);
    assert!(c_png.starts_with(b"\x89PNG\r\n\x1a\n") && c_png.len() > 2048);

    // 3. --self-test [output path] runs full isolated hidden suite and passes all checks.
    let report = dir.join("self-test-report.txt");
    let st_status = Command::new(exe)
        .args(["--self-test", report.to_str().unwrap()])
        .status()
        .expect("run --self-test");
    let text = fs::read_to_string(&report).expect("read self-test report");
    assert_eq!(st_status.code(), Some(0), "self-test failed:\n{text}");
    assert!(
        text.contains("OVERALL: PASS"),
        "expected OVERALL: PASS in report:\n{text}"
    );
    assert!(
        text.contains("[PASS] CURSOR_PACING_LIVE_MEASUREMENT_AND_CLOSE"),
        "expected live pacing measurement pass:\n{text}"
    );
    assert!(
        !text.contains("[FAIL]"),
        "unexpected FAIL entry in report:\n{text}"
    );
    assert!(
        text.contains("GifWalker Self-Test Report"),
        "expected report header:\n{text}"
    );
}
