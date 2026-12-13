//! Isolated hidden end-to-end acceptance self-test suite (`--self-test [output path]`).
//!
//! Safety guarantees:
//! - Zero visible GUI windows (`SourceConstantAlpha = 0`, `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`).
//! - Never touches `%LOCALAPPDATA%\GifWalker`.
//! - Never signals or locks the active `Local\GifWalker` single-instance namespace.
//! - Never writes Windows Registry or startup entries.
//! - Cleans up temporary test artifacts via Windows Recycle Bin (no permanent deletion).

use crate::{
    app::Controller,
    bridge::{Action, Screen},
    gif_decode::{decode_scaled_reader, DecodeError},
    media::{self, Decoder, Media, Purpose, Source, DEFAULT},
    motion::{
        self, clamp_picked_range, desktop, fit, min_visible_height_px, normalize_refresh_hz,
        should_mirror_horizontal, Area, DeterministicPacer, Display, Follower, Walker,
        CURSOR_IDLE_MAX_INTERVAL_MS, CURSOR_MAX_WIDTH_PX,
    },
    native::{self, foreground_rect_for_hwnd, recycle_path, Instance},
    overlay::{init_dpi_awareness, pump_messages, HighResTimer, LayeredWindow},
    profile::{
        Change, CursorFacingMode, CursorFollowMode, Profile, Role, Settings, SourceFacing, WalkMode,
    },
    render::{Pose, Sprite},
    ui::{tray::Command as TrayCommand, Ui},
};
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::Cursor,
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::RECT,
    UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GetWindowRect, IsWindow, IsWindowVisible, SendMessageW, GWL_EXSTYLE,
        HTTRANSPARENT, WM_NCHITTEST, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    },
};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(tag: &str) -> Result<PathBuf, String> {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    const DIR_PREFIX: &str = "GifWalker-SelfTest";
    let dir = std::env::temp_dir().join(format!(
        "{DIR_PREFIX}-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).map_err(|e| format!("create temp dir: {e}"))?;
    Ok(dir)
}

fn make_solid_gif(w: u16, h: u16, rgb: [u8; 3]) -> Vec<u8> {
    let mut buf = Vec::new();
    let palette = [rgb[0], rgb[1], rgb[2], 0, 0, 0];
    {
        let mut enc = gif::Encoder::new(&mut buf, w, h, &palette).expect("gif encoder");
        let mut frame =
            gif::Frame::from_indexed_pixels(w, h, vec![0u8; w as usize * h as usize], None);
        frame.delay = 10;
        enc.write_frame(&frame).expect("write gif frame");
    }
    buf
}

fn make_anim_gif(w: u16, h: u16, frames: usize, delay_cs: u16) -> Vec<u8> {
    let mut buf = Vec::new();
    let palette = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
    {
        let mut enc = gif::Encoder::new(&mut buf, w, h, &palette).expect("gif encoder");
        enc.set_repeat(gif::Repeat::Infinite).expect("repeat");
        for i in 0..frames {
            let color = (i % 4) as u8;
            let mut frame =
                gif::Frame::from_indexed_pixels(w, h, vec![color; w as usize * h as usize], None);
            frame.delay = delay_cs;
            enc.write_frame(&frame).expect("write anim frame");
        }
    }
    buf
}

fn make_four_quadrant_gif(w: u16, h: u16, split_y: u16) -> Vec<u8> {
    let mut buf = Vec::new();
    // 0: Red, 1: Lime, 2: Blue, 3: Yellow
    let palette = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
    let mut pixels = vec![0u8; w as usize * h as usize];
    let mid_x = w / 2;
    for y in 0..h {
        for x in 0..w {
            let idx = y as usize * w as usize + x as usize;
            pixels[idx] = match (y < split_y, x < mid_x) {
                (true, true) => 0,   // Red
                (true, false) => 1,  // Green
                (false, true) => 2,  // Blue
                (false, false) => 3, // Yellow
            };
        }
    }
    {
        let mut enc = gif::Encoder::new(&mut buf, w, h, &palette).expect("gif encoder");
        let mut frame = gif::Frame::from_indexed_pixels(w, h, pixels, None);
        frame.delay = 10;
        enc.write_frame(&frame).expect("write quad frame");
    }
    buf
}

fn make_display(id: &str, area: Area, work: Area, hz: u32, dpi: u32) -> Display {
    Display {
        info: Screen {
            id: id.to_owned(),
            label: format!("{id} {}×{} {hz}Hz", area.width(), area.height()),
            left: area.left,
            top: area.top,
            right: area.right,
            bottom: area.bottom,
        },
        area,
        work,
        hz,
        dpi_x: dpi,
        dpi_y: dpi,
    }
}

fn window_rect(hwnd: windows_sys::Win32::Foundation::HWND) -> Option<Area> {
    let mut rc = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rc) } != 0 {
        Some(Area {
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
        })
    } else {
        None
    }
}

#[derive(Default)]
struct QuadStats {
    height: u32,
    left_red: usize,
    left_green: usize,
    right_red: usize,
    right_green: usize,
    blue: usize,
    yellow: usize,
}

fn inspect_quadrants(w: u32, h: u32, bgra: &[u8]) -> QuadStats {
    let mut s = QuadStats {
        height: h,
        ..Default::default()
    };
    let mid_x = w / 2;
    for y in 0..h {
        for x in 0..w {
            let idx = (y * w + x) as usize * 4;
            let b = bgra[idx];
            let g = bgra[idx + 1];
            let r = bgra[idx + 2];
            let a = bgra[idx + 3];
            if a < 200 {
                continue;
            }
            let is_red = r > 180 && g < 70 && b < 70;
            let is_green = g > 180 && r < 70 && b < 70;
            let is_blue = b > 180 && r < 70 && g < 70;
            let is_yellow = r > 180 && g > 180 && b < 70;

            if is_blue {
                s.blue += 1;
            } else if is_yellow {
                s.yellow += 1;
            }

            if x >= 2 && x + 2 < mid_x {
                if is_red {
                    s.left_red += 1;
                } else if is_green {
                    s.left_green += 1;
                }
            } else if x >= mid_x + 2 && x + 2 < w {
                if is_red {
                    s.right_red += 1;
                } else if is_green {
                    s.right_green += 1;
                }
            }
        }
    }
    s
}

fn wait_decoder_done(ctrl: &mut Controller, ui: &mut Ui, role: Role, timeout: Duration) -> bool {
    let start = Instant::now();
    let idx = media::index(role);
    let tray = None;
    while start.elapsed() < timeout {
        if ctrl.poll_decoders(ui, &tray, Instant::now()) && !ctrl.slots[idx].decoder.is_waiting() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

pub fn run_self_test(output: Option<&Path>) -> i32 {
    init_dpi_awareness();
    let report_path = match output {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()
            .ok()
            .and_then(|e| e.parent().map(|d| d.join("test-result.txt")))
            .unwrap_or_else(|| PathBuf::from("test-result.txt")),
    };

    const REPORT_TITLE: &str = "GifWalker Self-Test Report";
    let mut lines = vec![
        REPORT_TITLE.to_owned(),
        "Mode: Isolated Hidden Native Win32 Integration Suite".to_owned(),
        "------------------------------------------------------------".to_owned(),
    ];
    let mut passed = 0usize;
    let mut failed = 0usize;

    let mut record = |name: &str, ok: bool, detail: String| {
        if ok {
            passed += 1;
        } else {
            failed += 1;
        }
        lines.push(format!(
            "[{}] {name}: {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
    };

    let temp_dir = match make_temp_dir("suite") {
        Ok(d) => d,
        Err(e) => {
            record("TEMP_SANDBOX_INIT", false, e);
            let _ = write_report(&report_path, &lines, passed, failed);
            return 1;
        }
    };

    let real_displays = native::displays().unwrap_or_else(|_| {
        vec![make_display(
            r"\\.\DISPLAY1",
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            60,
            96,
        )]
    });
    let primary_mon = real_displays[0].clone();

    // 1. GIF_LOAD_DEFAULT
    let default_media = Media::decode(&Source::Builtin, Role::Desktop, 72, || false).ok();
    let (gif_default_ok, default_detail) = if let Some(ref m) = default_media {
        let f0 = &m.animation.frames[0];
        let mut transparent = 0usize;
        let mut opaque = 0usize;
        for px in f0.bgra.as_chunks::<4>().0 {
            if px[3] == 0 {
                transparent += 1;
            } else if px[3] == 255 {
                opaque += 1;
            }
        }
        let ok = m.animation.frames.len() > 1
            && m.animation.orig_width > 0
            && m.animation.orig_height > 0
            && f0.delay_ms >= 20
            && transparent > 0
            && opaque > 0;
        (
            ok,
            format!(
                "size={}x{}, frames={}, delay0={}ms, transparentPx={}, opaquePx={}",
                m.animation.orig_width,
                m.animation.orig_height,
                m.animation.frames.len(),
                f0.delay_ms,
                transparent,
                opaque
            ),
        )
    } else {
        (false, "failed to decode builtin default gif".into())
    };
    record("GIF_LOAD_DEFAULT", gif_default_ok, default_detail);
    let default_media = Arc::new(default_media.expect("builtin default gif must decode"));

    // 2. GIF_LOAD_CUSTOM_AND_FALLBACK
    {
        let custom_path = temp_dir.join("custom.gif");
        let corrupt_path = temp_dir.join("corrupt.gif");
        let _ = fs::write(&custom_path, DEFAULT);
        let _ = fs::write(&corrupt_path, b"NOT_A_GIF_FILE_12345");
        let custom = Media::decode(&Source::File(custom_path), Role::Desktop, 72, || false);
        let corrupt = Media::decode(&Source::File(corrupt_path), Role::Desktop, 72, || false);
        let ok = custom
            .as_ref()
            .is_ok_and(|m| m.animation.frames.len() == default_media.animation.frames.len())
            && corrupt.is_err();
        record(
            "GIF_LOAD_CUSTOM_AND_FALLBACK",
            ok,
            format!(
                "customOk={}, corruptRejected={}",
                custom.is_ok(),
                corrupt.is_err()
            ),
        );
    }

    // 3. SETTINGS_ROUNDTRIP_AND_RECOVERY
    {
        let prof_dir = temp_dir.join("s3-profile");
        let mut p = Profile::open_in_place(&prof_dir).expect("open s3");
        let first_run = p.first_run;
        let saved = Settings {
            desktop_enabled: true,
            cursor_enabled: true,
            original_facing: SourceFacing::Left,
            size_px: 96,
            speed_px_per_sec: 145.5,
            mode: WalkMode::CustomSegment,
            vertical_offset_px: 40,
            clip_at_taskbar: false,
            custom_left_px: 150,
            custom_right_px: 850,
            custom_baseline_y_px: 540,
            screen_id: primary_mon.info.id.clone(),
            click_through: false,
            topmost: false,
            start_with_windows: false,
            ..Settings::default()
        };
        let save_ok = p.save(saved.clone(), Change::Keep, Change::Keep).is_ok();
        let reopened = Profile::open_in_place(&prof_dir).expect("reopen s3");

        let mut neg = Settings {
            vertical_offset_px: -999,
            ..Settings::default()
        };
        neg.normalize();
        let mut pos = Settings {
            vertical_offset_px: 999,
            ..Settings::default()
        };
        pos.normalize();

        // Corrupt-only recovery (no backup) -> falls back to defaults
        let corrupt_dir = temp_dir.join("s3-corrupt");
        let _ = fs::create_dir_all(&corrupt_dir);
        let _ = fs::write(corrupt_dir.join("settings.json"), "{ invalid json !!!");
        let recovered = Profile::open_in_place(&corrupt_dir).expect("recover corrupt");

        let ok = first_run
            && save_ok
            && !reopened.first_run
            && reopened.settings == saved
            && neg.vertical_offset_px == -320
            && pos.vertical_offset_px == 320
            && recovered.settings.original_facing == SourceFacing::Right
            && recovered.settings.vertical_offset_px == 0
            && recovered.settings.clip_at_taskbar
            && recovered.settings.click_through
            && recovered.settings.topmost
            && !recovered.settings.start_with_windows;
        record(
            "SETTINGS_ROUNDTRIP_AND_RECOVERY",
            ok,
            format!(
                "firstRun={first_run}, roundtrip={}, clamps=({},{}), corruptRecover={}",
                reopened.settings == saved,
                neg.vertical_offset_px,
                pos.vertical_offset_px,
                recovered.settings.click_through
            ),
        );
    }

    // 4. Profile in-place isolation (fresh install vs existing profile)
    {
        let sibling_other = temp_dir.join("s4-sibling-other");
        let fresh_prod = temp_dir.join("s4-prod-fresh");
        let existing_prod = temp_dir.join("s4-prod-existing");
        let _ = fs::create_dir_all(sibling_other.join("assets"));
        let desk_bytes = make_solid_gif(48, 32, [30, 144, 255]);
        let cur_bytes = make_solid_gif(32, 32, [255, 105, 180]);
        let _ = fs::write(sibling_other.join("assets/desktop.gif"), &desk_bytes);
        let _ = fs::write(
            sibling_other.join("settings.json"),
            r#"{"SizePx":180,"DesktopManagedAsset":"assets/desktop.gif"}"#,
        );

        let p_fresh = Profile::open_in_place(&fresh_prod).expect("open fresh in-place");
        let p_second = Profile::open_in_place(&fresh_prod).expect("reopen fresh in-place");

        let _ = fs::create_dir_all(existing_prod.join("assets"));
        let _ = fs::write(existing_prod.join("assets/desktop.gif"), &desk_bytes);
        let _ = fs::write(existing_prod.join("assets/cursor.gif"), &cur_bytes);
        let existing_json = serde_json::json!({
            "DesktopEnabled": true,
            "CursorEnabled": true,
            "GifPath": temp_dir.join("orig-d.gif").to_string_lossy(),
            "DesktopManagedAsset": "assets/desktop.gif",
            "CursorGifPath": temp_dir.join("orig-c.gif").to_string_lossy(),
            "CursorManagedAsset": "assets/cursor.gif",
            "SizePx": 88,
            "UnknownFutureField": 42
        })
        .to_string();
        let _ = fs::write(existing_prod.join("settings.json"), existing_json);
        let p_existing = Profile::open_in_place(&existing_prod).expect("open existing in-place");

        let ok = p_fresh.first_run
            && !p_second.first_run
            && p_fresh.settings.size_px == Settings::default().size_px
            && !p_existing.first_run
            && p_existing.settings.size_px == 88
            && p_existing
                .settings
                .extra
                .get("UnknownFutureField")
                .and_then(|v| v.as_i64())
                == Some(42)
            && p_existing.bytes(Role::Desktop) == desk_bytes
            && p_existing.bytes(Role::Cursor) == cur_bytes;
        record(
            "PRODUCTION_IN_PLACE_ISOLATION",
            ok,
            format!(
                "freshFirstRun={}, secondRun={}, existingSize={}, unknownPreserved={}",
                p_fresh.first_run,
                !p_second.first_run,
                p_existing.settings.size_px,
                p_existing.settings.extra.contains_key("UnknownFutureField"),
            ),
        );
    }

    // 5, 6, 7, 8, 9. Real Hidden Desktop Sprite Window Tests (Bounds, Mirror, Custom, ClickThrough, Fullscreen, Resize)
    {
        let mut settings = Settings {
            size_px: 72,
            speed_px_per_sec: 360.0,
            mode: WalkMode::Taskbar,
            screen_id: primary_mon.info.id.clone(),
            click_through: true,
            topmost: true,
            ..Settings::default()
        };
        let mut walker = Walker::default();
        let mut t = Instant::now();
        let mut sprite = Sprite::new_hidden(&default_media, t);
        let layout = desktop(&primary_mon, &settings, default_media.aspect());
        walker.reset(layout, true);

        let mut seen_frames = HashSet::new();
        let mut seen_right = false;
        let mut seen_left = false;
        let mut all_in_bounds = true;
        let steps = (((layout.right - layout.left) as f64 * 2.4)
            / (settings.speed_px_per_sec * 0.05))
            .ceil() as usize
            + 12;
        for _ in 0..steps {
            t += Duration::from_millis(50);
            let (x, flip) = walker.step(layout, &settings, 0.05, false);
            let pose = Pose {
                pos: (x, layout.y),
                size: (layout.width, layout.height),
                visible: layout.visible,
                flip,
                pass: settings.click_through,
                top: settings.topmost,
            };
            let _ = sprite.draw(t, &default_media, pose, Duration::from_millis(16));
            seen_frames.insert(sprite.frame_index());
            if walker.facing_right() {
                seen_right = true;
            } else {
                seen_left = true;
            }
            if let Some(rc) = sprite.hwnd().and_then(window_rect) {
                if rc.left < layout.left - 2 || rc.right > layout.right + 2 {
                    all_in_bounds = false;
                }
            }
        }
        let rect_after = sprite.hwnd().and_then(window_rect);
        let aspect_ok = rect_after.is_some_and(|r| {
            r.height() > 0
                && (f64::from(r.width()) / f64::from(r.height()) - default_media.aspect()).abs()
                    < 0.08
        });
        let anim_ok = seen_frames.len() > 1
            && seen_right
            && seen_left
            && walker.bounces >= 2
            && all_in_bounds
            && aspect_ok;
        record(
            "WINDOW_ANIMATION_BOUNDS_MIRROR",
            anim_ok,
            format!(
                "framesSeen={}, bounces={}, mirrored={}, inBounds={all_in_bounds}, aspectOk={aspect_ok}",
                seen_frames.len(),
                walker.bounces,
                seen_right && seen_left
            ),
        );

        // 6. CUSTOM_RANGE
        let seg_left = primary_mon.work.left + 100;
        let seg_right = (primary_mon.work.right - 100).min(seg_left + 420);
        let seg_base = primary_mon.work.top + (primary_mon.work.height() - 40).min(420);
        settings.mode = WalkMode::CustomSegment;
        settings.custom_left_px = seg_left;
        settings.custom_right_px = seg_right;
        settings.custom_baseline_y_px = seg_base;
        let custom_layout = desktop(&primary_mon, &settings, default_media.aspect());
        walker.clamp_to(custom_layout);
        let bounces_before = walker.bounces;
        let mut custom_in_bounds = true;
        for _ in 0..60 {
            t += Duration::from_millis(50);
            let (x, flip) = walker.step(custom_layout, &settings, 0.05, false);
            let pose = Pose {
                pos: (x, custom_layout.y),
                size: (custom_layout.width, custom_layout.height),
                visible: custom_layout.visible,
                flip,
                pass: settings.click_through,
                top: settings.topmost,
            };
            let _ = sprite.draw(t, &default_media, pose, Duration::from_millis(16));
            if let Some(rc) = sprite.hwnd().and_then(window_rect) {
                if rc.left < seg_left - 2
                    || rc.right > seg_right + 2
                    || (rc.bottom - seg_base).abs() > 2
                {
                    custom_in_bounds = false;
                }
            }
        }
        let custom_bounces = walker.bounces - bounces_before;
        record(
            "CUSTOM_RANGE",
            custom_in_bounds && custom_bounces >= 2,
            format!(
                "range=[{seg_left}..{seg_right}]@{seg_base}, bounces={custom_bounces}, inBounds={custom_in_bounds}"
            ),
        );

        // 7. CLICK_THROUGH_HITTEST
        let hwnd = sprite.hwnd().expect("sprite hwnd");
        let ex_on = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        let has_trans_on = (ex_on & WS_EX_TRANSPARENT) != 0;
        let hit_res = unsafe { SendMessageW(hwnd, WM_NCHITTEST, 0, 0) };
        let hit_trans = hit_res == HTTRANSPARENT as isize;
        let mut pose = sprite.pose().unwrap();
        pose.pass = false;
        t += Duration::from_millis(20);
        let _ = sprite.draw(t, &default_media, pose, Duration::from_millis(16));
        let ex_off = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        let cleared_off = (ex_off & WS_EX_TRANSPARENT) == 0;
        pose.pass = true;
        t += Duration::from_millis(20);
        let _ = sprite.draw(t, &default_media, pose, Duration::from_millis(16));
        let restored_on =
            (unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 } & WS_EX_TRANSPARENT) != 0;
        record(
            "CLICK_THROUGH_HITTEST",
            has_trans_on && hit_trans && cleared_off && restored_on,
            format!(
                "on={has_trans_on}, hit={hit_res}, offCleared={cleared_off}, restored={restored_on}"
            ),
        );

        // 8. FULLSCREEN_HIDE_RESUME (in-process invisible layered window covering primary_mon)
        let mut synth_fs = LayeredWindow::new_hidden(
            primary_mon.area.width() as u32,
            primary_mon.area.height() as u32,
            primary_mon.area.left,
            primary_mon.area.top,
        )
        .expect("synth fs window");
        let empty = vec![0u8; (primary_mon.area.width() * primary_mon.area.height() * 4) as usize];
        let _ = synth_fs.present(&empty, false, primary_mon.area.left, primary_mon.area.top);
        synth_fs.show_no_activate();
        pump_messages();
        let fs_visible = unsafe { IsWindowVisible(synth_fs.hwnd()) != 0 };
        let fg_area = unsafe { foreground_rect_for_hwnd(synth_fs.hwnd(), true) };
        let detected = fg_area.is_some_and(|r| primary_mon.area.covered_by(r));
        if detected {
            sprite.hide();
        }
        let hidden_while_fs = !sprite.is_visible() && unsafe { IsWindowVisible(hwnd) == 0 };
        drop(synth_fs);
        pump_messages();
        t += Duration::from_millis(20);
        let _ = sprite.draw(t, &default_media, pose, Duration::from_millis(16));
        let resumed_after_fs = sprite.is_visible() && unsafe { IsWindowVisible(hwnd) != 0 };
        record(
            "FULLSCREEN_HIDE_RESUME",
            fs_visible && detected && hidden_while_fs && resumed_after_fs,
            format!(
                "wsVisible={fs_visible}, detected={detected}, hidden={hidden_while_fs}, resumed={resumed_after_fs}"
            ),
        );

        // 9. RESIZE_NO_X_OVERFLOW_ON_APPLY
        settings.size_px = 48;
        let small_layout = desktop(&primary_mon, &settings, default_media.aspect());
        for _ in 0..80 {
            let _ = walker.step(small_layout, &settings, 0.05, false);
            if walker.x() >= f64::from(seg_right - small_layout.width as i32 - 2) {
                break;
            }
        }
        settings.size_px = 140;
        let big_layout = desktop(&primary_mon, &settings, default_media.aspect());
        walker.clamp_to(big_layout);
        let (rx, rflip) = walker.step(big_layout, &settings, 0.0, true);
        t += Duration::from_millis(20);
        let _ = sprite.draw(
            t,
            &default_media,
            Pose {
                pos: (rx, big_layout.y),
                size: (big_layout.width, big_layout.height),
                visible: big_layout.visible,
                flip: rflip,
                pass: true,
                top: true,
            },
            Duration::from_millis(16),
        );
        let resized_ok = sprite
            .hwnd()
            .and_then(window_rect)
            .is_some_and(|r| r.left >= seg_left - 2 && r.right <= seg_right + 2);
        record(
            "RESIZE_NO_X_OVERFLOW_ON_APPLY",
            resized_ok,
            format!("range=[{seg_left}..{seg_right}], bigW={}", big_layout.width),
        );
    }

    // 10. GIF_SAME_PATH_REPLACEMENT_RELOAD
    {
        let prof_dir = temp_dir.join("s10-profile");
        let p_gif = temp_dir.join("same-path.gif");
        let _ = fs::write(&p_gif, make_solid_gif(48, 24, [10, 120, 200]));
        let mut prof = Profile::open_in_place(&prof_dir).expect("s10 profile");
        let m1 = Media::decode(&Source::File(p_gif.clone()), Role::Desktop, 72, || false).unwrap();
        let _ = prof.save(
            prof.settings.clone(),
            Change::Import(p_gif.clone(), (*m1.bytes).clone()),
            Change::Keep,
        );
        let _ = fs::write(&p_gif, make_solid_gif(32, 32, [200, 120, 10]));
        let m2 = Media::decode(&Source::File(p_gif.clone()), Role::Desktop, 72, || false).unwrap();
        let _ = prof.save(
            prof.settings.clone(),
            Change::Import(p_gif.clone(), (*m2.bytes).clone()),
            Change::Keep,
        );
        let reloaded_bytes = prof.bytes(Role::Desktop);
        let m3 = Media::decode(
            &Source::Captured(Arc::new(reloaded_bytes)),
            Role::Desktop,
            72,
            || false,
        )
        .unwrap();
        let ok = m1.animation.orig_width == 48
            && m3.animation.orig_width == 32
            && m3.animation.orig_height == 32;
        record(
            "GIF_SAME_PATH_REPLACEMENT_RELOAD",
            ok,
            format!(
                "before={}x{}, after={}x{}",
                m1.animation.orig_width,
                m1.animation.orig_height,
                m3.animation.orig_width,
                m3.animation.orig_height
            ),
        );
    }

    // 11. GEOMETRY_NARROW_WIDE_TALL_ASPECT
    {
        let mon1080 = make_display(
            r"\\.\DISPLAY_SYNTH1",
            Area {
                left: 0,
                top: 0,
                right: 1080,
                bottom: 1080,
            },
            Area {
                left: 0,
                top: 0,
                right: 1080,
                bottom: 1040,
            },
            60,
            96,
        );
        let narrow_s = Settings {
            mode: WalkMode::CustomSegment,
            custom_left_px: 100,
            custom_right_px: 148,
            custom_baseline_y_px: 600,
            size_px: 72,
            speed_px_per_sec: 120.0,
            screen_id: mon1080.info.id.clone(),
            ..Settings::default()
        };
        let nl = desktop(&mon1080, &narrow_s, 96.0 / 72.0);
        let mut nw = Walker::default();
        nw.reset(nl, true);
        let mut stayed = true;
        for _ in 0..60 {
            nw.step(nl, &narrow_s, 0.05, false);
            if nw.x() < 99.5 || nw.x() + f64::from(nl.width) > 148.5 {
                stayed = false;
            }
        }
        let narrow_aspect = f64::from(nl.width) / f64::from(nl.height);
        let narrow_ok = nl.left == 100
            && nl.right == 148
            && nl.width < 48
            && (narrow_aspect - 96.0 / 72.0).abs() < 0.05
            && nw.bounces >= 2
            && stayed;

        let wide_s = Settings {
            mode: WalkMode::Taskbar,
            size_px: 320,
            screen_id: mon1080.info.id.clone(),
            ..Settings::default()
        };
        let wl = desktop(&mon1080, &wide_s, 10.0);
        let wide_ok =
            wl.width < 1080 && (f64::from(wl.width) / f64::from(wl.height) - 10.0).abs() < 0.15;

        let tall_s = Settings {
            mode: WalkMode::Taskbar,
            size_px: 72,
            screen_id: mon1080.info.id.clone(),
            ..Settings::default()
        };
        let tl = desktop(&mon1080, &tall_s, 0.1);
        let tall_ok =
            tl.width < 16 && (f64::from(tl.width) / f64::from(tl.height) - 0.1).abs() < 0.02;

        record(
            "GEOMETRY_NARROW_WIDE_TALL_ASPECT",
            narrow_ok && wide_ok && tall_ok,
            format!(
                "narrow={}x{}(bounces={}), wide={}x{}, tall={}x{}",
                nl.width, nl.height, nw.bounces, wl.width, wl.height, tl.width, tl.height
            ),
        );
    }

    // 12. GEOMETRY_OFFSET_MONITOR_AND_PICK
    {
        let synth = vec![
            make_display(
                r"\\.\DISPLAY_PRIMARY",
                Area {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                Area {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1040,
                },
                60,
                96,
            ),
            make_display(
                r"\\.\DISPLAY_OFFSET2",
                Area {
                    left: 1920,
                    top: 400,
                    right: 3840,
                    bottom: 1480,
                },
                Area {
                    left: 1920,
                    top: 400,
                    right: 3840,
                    bottom: 1440,
                },
                120,
                120,
            ),
        ];
        let s_switch = Settings {
            mode: WalkMode::CustomSegment,
            screen_id: r"\\.\DISPLAY_OFFSET2".into(),
            custom_left_px: 120,
            custom_right_px: 920,
            custom_baseline_y_px: 600,
            ..Settings::default()
        };
        let d_sw = motion::selected(&synth, &s_switch);
        let l_sw = desktop(d_sw, &s_switch, 1.0);
        let switched_ok = d_sw.info.id == r"\\.\DISPLAY_OFFSET2"
            && l_sw.left >= 1920
            && l_sw.right <= 3840
            && (l_sw.right - l_sw.left) >= 200
            && l_sw.y + l_sw.height as i32 >= 400
            && l_sw.y + l_sw.height as i32 <= 1480;

        let s_gap = Settings {
            mode: WalkMode::CustomSegment,
            screen_id: r"\\.\DISPLAY_OFFSET2".into(),
            custom_left_px: 2100,
            custom_right_px: 2700,
            custom_baseline_y_px: 100,
            ..Settings::default()
        };
        let l_gap = desktop(motion::selected(&synth, &s_gap), &s_gap, 1.0);
        let gap_base = l_gap.y + l_gap.height as i32;
        let gap_ok = (400..=1480).contains(&gap_base);

        let s_disc = Settings {
            mode: WalkMode::CustomSegment,
            screen_id: r"\\.\DISPLAY_GONE".into(),
            custom_left_px: 4000,
            custom_right_px: 4600,
            custom_baseline_y_px: 500,
            ..Settings::default()
        };
        let d_disc = motion::selected(&synth, &s_disc);
        let l_disc = desktop(d_disc, &s_disc, 1.0);
        let disc_ok = d_disc.info.id == r"\\.\DISPLAY_PRIMARY"
            && l_disc.left >= 0
            && l_disc.right <= 1920
            && (l_disc.right - l_disc.left) >= 200;

        let (pl, pr, _, pmon) = clamp_picked_range(1800, 2300, 600, &synth);
        let pick_ok = pmon.info.id == r"\\.\DISPLAY_PRIMARY" && pl == 1800 && pr == 1920;

        record(
            "GEOMETRY_OFFSET_MONITOR_AND_PICK",
            switched_ok && gap_ok && disc_ok && pick_ok,
            format!("switched={switched_ok}, gapY={gap_base}, disc={disc_ok}, pick=[{pl}..{pr}]"),
        );
    }

    // 13. PREFLIGHT_CAPS_NAN_AND_SINGLE_INSTANCE
    {
        let huge_header: [u8; 14] = [
            b'G', b'I', b'F', b'8', b'9', b'a', 0x10, 0x27, 0x10, 0x27, 0x00, 0x00, 0x00, 0x3b,
        ];
        let cap_rejected = matches!(
            decode_scaled_reader(Cursor::new(&huge_header), 64),
            Err(DecodeError::Rejected(_))
        );
        let mut nan_s = Settings {
            speed_px_per_sec: f64::NAN,
            ..Settings::default()
        };
        nan_s.normalize();
        let mut inf_s = Settings {
            speed_px_per_sec: f64::INFINITY,
            ..Settings::default()
        };
        inf_s.normalize();
        let nan_safe = nan_s.speed_px_per_sec.is_finite() && inf_s.speed_px_per_sec.is_finite();

        const SELF_TEST_PREFIX: &str = r"Local\GifWalker-SelfTest";
        let prefix = format!(
            r"{SELF_TEST_PREFIX}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let _ = native::events();
        let primary = Instance::acquire_named(&prefix, false).ok().flatten();
        let secondary_open = Instance::acquire_named(&prefix, false).ok();
        let open_signaled = if let Some(ref p) = primary {
            p.poll_signals();
            native::events().contains(&native::Event::Open)
        } else {
            false
        };
        let secondary_exit = Instance::acquire_named(&prefix, true).ok();
        let exit_signaled = if let Some(ref p) = primary {
            p.poll_signals();
            native::events().contains(&native::Event::Quit)
        } else {
            false
        };
        drop(primary);
        let reacquired = Instance::acquire_named(&prefix, false)
            .ok()
            .flatten()
            .is_some();

        let ipc_ok = secondary_open.is_some_and(|o| o.is_none())
            && secondary_exit.is_some_and(|o| o.is_none())
            && open_signaled
            && exit_signaled
            && reacquired;
        record(
            "PREFLIGHT_CAPS_NAN_AND_SINGLE_INSTANCE",
            cap_rejected && nan_safe && ipc_ok,
            format!(
                "capRejected={cap_rejected}, nanSafe={nan_safe}, ipcOpen={open_signaled}, ipcExit={exit_signaled}, reacquired={reacquired}"
            ),
        );
    }

    // 14. EXTREME_ASPECT_RATIO_PRESERVATION
    {
        let (tw, th) = fit(1.0 / 25.0, 100, u32::MAX);
        let (ww, wh) = fit(20.0, 30, u32::MAX);
        let ok = tw == 4 && th == 100 && ww == 600 && wh == 30;
        record(
            "EXTREME_ASPECT_RATIO_PRESERVATION",
            ok,
            format!("1:25={tw}x{th}, 20:1={ww}x{wh}"),
        );
    }

    // 15. ASYNC_DECODE_GENERATION_AND_CANCEL
    {
        let mut dec = Decoder::new(Role::Desktop);
        let g1 = Arc::new(make_anim_gif(24, 24, 2, 10));
        let g2 = Arc::new(make_anim_gif(40, 20, 3, 8));
        let g3 = Arc::new(make_anim_gif(56, 28, 4, 6));
        dec.submit(Source::Captured(g1), 48, Purpose::Pick);
        dec.submit(Source::Captured(g2), 64, Purpose::Pick);
        dec.submit(Source::Captured(g3), 80, Purpose::Pick);
        let final_gen = dec.generation();
        let start = Instant::now();
        let mut delivered = None;
        while start.elapsed() < Duration::from_secs(3) {
            if let Some(res) = dec.poll() {
                delivered = Some(res);
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let ok = delivered.as_ref().is_some_and(|d| {
            d.role == Role::Desktop
                && d.media.as_ref().is_ok_and(|m| {
                    m.animation.orig_width == 56
                        && m.animation.orig_height == 28
                        && m.requested == 80
                })
        }) && !dec.is_waiting()
            && final_gen == 3;
        drop(dec);
        record(
            "ASYNC_DECODE_GENERATION_AND_CANCEL",
            ok,
            format!("finalGen={final_gen}, deliveredLatest={ok}"),
        );
    }

    // 16 & 17. DROP_AND_INVALID_REJECTION + PET_WINDOW_DROP_AND_CLICK_THROUGH
    {
        let prof_dir = temp_dir.join("s16-profile");
        let unicode_dir = temp_dir.join("測試 資料夾");
        let _ = fs::create_dir_all(&unicode_dir);
        let unicode_gif = unicode_dir.join("可愛 角色.GIF");
        let second_gif = unicode_dir.join("second pet.gif");
        let png_path = temp_dir.join("not-a-gif.png");
        let fake_gif = temp_dir.join("fake-png.gif");
        let dir_gif = temp_dir.join("folder.gif");
        let locked_gif = temp_dir.join("locked.gif");
        let _ = fs::write(&unicode_gif, make_solid_gif(40, 24, [60, 179, 113]));
        let _ = fs::write(&second_gif, make_solid_gif(48, 36, [255, 127, 80]));
        let _ = fs::write(&png_path, b"\x89PNG\r\n\x1a\nnotgif");
        let _ = fs::write(&fake_gif, b"\x89PNG\r\n\x1a\nnotgif");
        let _ = fs::create_dir_all(&dir_gif);
        let _ = fs::write(&locked_gif, make_solid_gif(28, 28, [106, 90, 205]));

        let prof = Profile::open_in_place(&prof_dir).expect("s16 profile");
        let mut ctrl = Controller::new(
            prof,
            real_displays.clone(),
            (100, 100),
            Instant::now(),
            true,
        )
        .unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        // Drop valid unicode GIF via Settings active tab action
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, unicode_gif.clone(), true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let drop1_ok = wait_decoder_done(&mut ctrl, &mut ui, Role::Desktop, Duration::from_secs(3))
            && ctrl.slots[0].saved.animation.orig_width == 40;

        // Invalid drops must be rejected without modifying saved state
        let mut all_rejected = true;
        for bad in [
            &png_path,
            &fake_gif,
            &dir_gif,
            &temp_dir.join("missing.gif"),
        ] {
            ctrl.handle_ui_action(
                Action::Select(Role::Desktop, bad.clone(), true),
                &mut ui,
                &mut tray,
                Instant::now(),
            );
            let _ = wait_decoder_done(&mut ctrl, &mut ui, Role::Desktop, Duration::from_secs(2));
            if ctrl.slots[0].saved.animation.orig_width != 40 {
                all_rejected = false;
            }
        }
        // Locked file rejected
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&locked_gif)
            .ok();
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, locked_gif.clone(), true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let _ = wait_decoder_done(&mut ctrl, &mut ui, Role::Desktop, Duration::from_secs(2));
        let locked_ok = lock.is_some() && ctrl.slots[0].saved.animation.orig_width == 40;
        drop(lock);

        record(
            "DROP_AND_INVALID_REJECTION",
            drop1_ok && all_rejected && locked_ok,
            format!(
                "unicodeDrop={drop1_ok}, invalidRejected={all_rejected}, lockedRejected={locked_ok}"
            ),
        );

        // 17. Desktop pet window drop blocked while click_through=true, allowed when false
        ctrl.handle_desktop_drop(Some(second_gif.clone()), &mut ui, &tray);
        let blocked_on =
            !ctrl.slots[0].decoder.is_waiting() && ctrl.slots[0].saved.animation.orig_width == 40;
        ctrl.handle_tray_command(
            TrayCommand::ToggleClickThrough(false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        ctrl.handle_desktop_drop(Some(second_gif.clone()), &mut ui, &tray);
        let allowed_off =
            wait_decoder_done(&mut ctrl, &mut ui, Role::Desktop, Duration::from_secs(3))
                && ctrl.slots[0].saved.animation.orig_width == 48
                && ctrl.profile.settings.gif_path == second_gif.to_string_lossy();
        ctrl.handle_tray_command(
            TrayCommand::ToggleClickThrough(true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let restored = ctrl.profile.settings.click_through;
        record(
            "PET_WINDOW_DROP_AND_CLICK_THROUGH",
            blocked_on && allowed_off && restored,
            format!(
                "blockedWhenOn={blocked_on}, allowedWhenOff={allowed_off}, restored={restored}"
            ),
        );
    }

    // 18. ORIGINAL_FACING_MIRROR_AND_PAUSED_APPLY
    {
        let mut s = Settings {
            mode: WalkMode::CustomSegment,
            custom_left_px: 100,
            custom_right_px: 460,
            custom_baseline_y_px: 400,
            size_px: 72,
            speed_px_per_sec: 360.0,
            original_facing: SourceFacing::Right,
            ..Settings::default()
        };
        let l = desktop(&primary_mon, &s, default_media.aspect());
        let mut w = Walker::default();
        w.reset(l, true);
        let (_, flip_rr) = w.step(l, &s, 0.0, false);
        let case_rr = w.facing_right() && !flip_rr;

        let pos_p1 = w.x();
        let b_p1 = w.bounces;
        s.original_facing = SourceFacing::Left;
        let (_, flip_lr) = w.step(l, &s, 0.05, true);
        let case_lr =
            w.facing_right() && (w.x() - pos_p1).abs() < 1e-6 && w.bounces == b_p1 && flip_lr;

        for _ in 0..60 {
            if !w.facing_right() {
                break;
            }
            w.step(l, &s, 0.05, false);
        }
        let (_, flip_ll) = w.step(l, &s, 0.0, true);
        let case_ll = !w.facing_right() && !flip_ll;

        let pos_p2 = w.x();
        let b_p2 = w.bounces;
        s.original_facing = SourceFacing::Right;
        let (_, flip_rl) = w.step(l, &s, 0.05, true);
        let case_rl =
            !w.facing_right() && (w.x() - pos_p2).abs() < 1e-6 && w.bounces == b_p2 && flip_rl;

        let matrix_ok = !should_mirror_horizontal(true, SourceFacing::Right)
            && should_mirror_horizontal(true, SourceFacing::Left)
            && !should_mirror_horizontal(false, SourceFacing::Left)
            && should_mirror_horizontal(false, SourceFacing::Right);
        record(
            "ORIGINAL_FACING_MIRROR_AND_PAUSED_APPLY",
            case_rr && case_lr && case_ll && case_rl && matrix_ok,
            format!("RR={case_rr}, LR_paused={case_lr}, LL={case_ll}, RL_paused={case_rl}"),
        );
    }

    // 19. TASKBAR_VERTICAL_OFFSET_CLIP_AND_PIXEL_CROP
    {
        let quad_bytes = Arc::new(make_four_quadrant_gif(96, 72, 32));
        let quad_media = Arc::new(
            Media::decode(&Source::Captured(quad_bytes), Role::Desktop, 72, || false).unwrap(),
        );
        let mut s = Settings {
            size_px: 72,
            speed_px_per_sec: 120.0,
            mode: WalkMode::Taskbar,
            vertical_offset_px: 0,
            clip_at_taskbar: true,
            screen_id: primary_mon.info.id.clone(),
            ..Settings::default()
        };
        let mut w = Walker::default();
        let mut t = Instant::now();
        let mut sprite = Sprite::new_hidden(&quad_media, t);
        let l0 = desktop(&primary_mon, &s, quad_media.aspect());
        w.reset(l0, true);
        let (x0, f0) = w.step(l0, &s, 0.0, false);
        let _ = sprite.draw(
            t,
            &quad_media,
            Pose {
                pos: (x0, l0.y),
                size: (l0.width, l0.height),
                visible: l0.visible,
                flip: f0,
                pass: true,
                top: true,
            },
            Duration::from_millis(16),
        );
        let r0 = sprite.hwnd().and_then(window_rect).unwrap();
        let (bw0, bh0, bits0) = sprite.copy_surface_bgra().unwrap();
        let q0 = inspect_quadrants(bw0, bh0, &bits0);
        let full_ok = l0.height == 72
            && l0.visible == 72
            && r0.height() == 72
            && r0.bottom == primary_mon.work.bottom
            && q0.left_red > 0
            && q0.right_green > 0
            && q0.blue > 0
            && q0.yellow > 0;

        // Apply +40 while paused -> top 32px crop, 0 blue/yellow, no X drift
        let x_before = w.x();
        s.vertical_offset_px = 40;
        let l40 = desktop(&primary_mon, &s, quad_media.aspect());
        let (x40, f40) = w.step(l40, &s, 0.05, true);
        t += Duration::from_millis(20);
        let _ = sprite.draw(
            t,
            &quad_media,
            Pose {
                pos: (x40, l40.y),
                size: (l40.width, l40.height),
                visible: l40.visible,
                flip: f40,
                pass: true,
                top: true,
            },
            Duration::from_millis(16),
        );
        let r40 = sprite.hwnd().and_then(window_rect).unwrap();
        let (bw40, bh40, bits40) = sprite.copy_surface_bgra().unwrap();
        let q40 = inspect_quadrants(bw40, bh40, &bits40);
        let crop_ok = (w.x() - x_before).abs() < 1e-6
            && l40.visible == 32
            && r40.height() == 32
            && r40.bottom == primary_mon.work.bottom
            && q40.height == 32
            && q40.left_red > 0
            && q40.right_green > 0
            && q40.left_green == 0
            && q40.right_red == 0
            && q40.blue == 0
            && q40.yellow == 0;

        // Horizontal mirror while clipped at +40 swaps left/right red & green
        s.original_facing = SourceFacing::Left;
        let (xm, fm) = w.step(l40, &s, 0.0, true);
        t += Duration::from_millis(20);
        let _ = sprite.draw(
            t,
            &quad_media,
            Pose {
                pos: (xm, l40.y),
                size: (l40.width, l40.height),
                visible: l40.visible,
                flip: fm,
                pass: false,
                top: true,
            },
            Duration::from_millis(16),
        );
        let (bwm, bhm, bitsm) = sprite.copy_surface_bgra().unwrap();
        let qm = inspect_quadrants(bwm, bhm, &bitsm);
        let mirror_crop_ok = fm
            && qm.height == 32
            && qm.left_green > 0
            && qm.right_red > 0
            && qm.left_red == 0
            && qm.right_green == 0
            && qm.blue == 0
            && qm.yellow == 0;

        // Shifted work area bottom updates clipped HWND bottom
        let mut shifted = primary_mon.clone();
        shifted.work.bottom -= 20;
        let ls = desktop(&shifted, &s, quad_media.aspect());
        let display_shift_ok = ls.visible == 32 && ls.y == shifted.work.bottom - 32;

        record(
            "TASKBAR_VERTICAL_OFFSET_CLIP_AND_PIXEL_CROP",
            full_ok && crop_ok && mirror_crop_ok && display_shift_ok,
            format!(
                "full={full_ok}, crop32={crop_ok}, mirrorCrop={mirror_crop_ok}, displayShift={display_shift_ok}"
            ),
        );
    }

    // 20. TASKBAR_VERTICAL_OFFSET_NEG_OFF_SMALL_CUSTOM
    {
        let mon = make_display(
            r"\\.\DISPLAY_TB",
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            60,
            96,
        );
        let short_mon = make_display(
            r"\\.\DISPLAY_SHORT",
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 240,
            },
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 200,
            },
            60,
            96,
        );
        let l_neg = desktop(
            &mon,
            &Settings {
                size_px: 72,
                vertical_offset_px: -40,
                clip_at_taskbar: true,
                ..Settings::default()
            },
            1.0,
        );
        let neg_ok = l_neg.visible == 72 && l_neg.y == 1040 - 72 - 40;

        let l_neg_clamp = desktop(
            &short_mon,
            &Settings {
                size_px: 72,
                vertical_offset_px: -320,
                clip_at_taskbar: true,
                ..Settings::default()
            },
            1.0,
        );
        let neg_clamp_ok = l_neg_clamp.y == short_mon.work.top && l_neg_clamp.visible == 72;

        let l_off = desktop(
            &mon,
            &Settings {
                size_px: 72,
                vertical_offset_px: 40,
                clip_at_taskbar: false,
                ..Settings::default()
            },
            1.0,
        );
        let off_past_ok = l_off.visible == 72 && l_off.y == 1008;

        let l_off_clamp = desktop(
            &mon,
            &Settings {
                size_px: 72,
                vertical_offset_px: 320,
                clip_at_taskbar: false,
                ..Settings::default()
            },
            1.0,
        );
        let off_clamp_ok = l_off_clamp.visible == 72 && l_off_clamp.y == 1008;

        let l_small = desktop(
            &mon,
            &Settings {
                size_px: 24,
                vertical_offset_px: 40,
                clip_at_taskbar: true,
                ..Settings::default()
            },
            1.0,
        );
        let small_ok =
            l_small.height == 24 && l_small.visible == 12 && min_visible_height_px(24) == 12;

        let l_big = desktop(
            &mon,
            &Settings {
                size_px: 72,
                vertical_offset_px: 320,
                clip_at_taskbar: true,
                ..Settings::default()
            },
            1.0,
        );
        let big_ok = l_big.visible == 18 && l_big.y + l_big.visible as i32 == mon.work.bottom;

        let l_cust = desktop(
            &mon,
            &Settings {
                size_px: 72,
                mode: WalkMode::CustomSegment,
                vertical_offset_px: 40,
                clip_at_taskbar: true,
                custom_left_px: 80,
                custom_right_px: 480,
                custom_baseline_y_px: 340,
                ..Settings::default()
            },
            1.0,
        );
        let cust_ok = l_cust.visible == 72 && l_cust.y == 340 - 72;

        record(
            "TASKBAR_VERTICAL_OFFSET_NEG_OFF_SMALL_CUSTOM",
            neg_ok && neg_clamp_ok && off_past_ok && off_clamp_ok && small_ok && big_ok && cust_ok,
            format!(
                "neg={neg_ok}, negClamp={neg_clamp_ok}, offPast={off_past_ok}, offClamp={off_clamp_ok}, small={small_ok}, big={big_ok}, cust={cust_ok}"
            ),
        );
    }

    // 21. V2_LEGACY_MIGRATION_AND_DETACHED_RELOAD
    {
        let prof_dir = temp_dir.join("s21-profile");
        let _ = fs::create_dir_all(&prof_dir);
        let legacy_gif = temp_dir.join("legacy-pet.gif");
        let orig_bytes = make_solid_gif(44, 28, [60, 179, 113]);
        let _ = fs::write(&legacy_gif, &orig_bytes);
        let legacy_json = serde_json::json!({
            "GifPath": legacy_gif.to_string_lossy(),
            "SizePx": 88,
            "SpeedPxPerSec": 120
        })
        .to_string();
        let _ = fs::write(prof_dir.join("settings.json"), legacy_json);

        let p1 = Profile::open_in_place(&prof_dir).expect("s21 migrate");
        // Overwrite and move original file away
        let _ = fs::write(&legacy_gif, make_solid_gif(90, 90, [220, 20, 60]));
        let _ = fs::rename(&legacy_gif, temp_dir.join("legacy-pet.gif.moved"));
        let p2 = Profile::open_in_place(&prof_dir).expect("s21 reload");
        let ok = p1.settings.size_px == 88
            && p2.settings.gif_path == legacy_gif.to_string_lossy()
            && !p2.settings.desktop_managed_asset.is_empty()
            && p2.bytes(Role::Desktop) == orig_bytes
            && !p2.settings.cursor_enabled
            && p2.settings.cursor_size_px == 64;
        record(
            "V2_LEGACY_MIGRATION_AND_DETACHED_RELOAD",
            ok,
            format!(
                "managed={}, bytesMatch={}",
                !p2.settings.desktop_managed_asset.is_empty(),
                p2.bytes(Role::Desktop) == orig_bytes
            ),
        );
    }

    // 22. V2_TWO_DISTINCT_GIFS_RELOAD_WITHOUT_ORIGINALS
    {
        let prof_dir = temp_dir.join("s22-profile");
        let a_bytes = make_solid_gif(52, 36, [30, 144, 255]);
        let b_bytes = make_solid_gif(40, 40, [255, 105, 180]);
        let gif_a = temp_dir.join("s22-a.gif");
        let gif_b = temp_dir.join("s22-b.gif");
        let _ = fs::write(&gif_a, &a_bytes);
        let _ = fs::write(&gif_b, &b_bytes);
        let mut p = Profile::open_in_place(&prof_dir).expect("s22 open");
        let ok1 = p
            .save(
                p.settings.clone(),
                Change::Import(gif_a.clone(), a_bytes.clone()),
                Change::Import(gif_b.clone(), b_bytes.clone()),
            )
            .is_ok();
        let _ = fs::write(&gif_a, b"corrupt-after-import");
        let _ = fs::rename(&gif_b, temp_dir.join("s22-b.gif.moved"));
        let mut toggled = p.settings.clone();
        toggled.click_through = false;
        toggled.cursor_enabled = true;
        toggled.cursor_size_px = 80;
        let ok2 = p.save(toggled, Change::Keep, Change::Keep).is_ok();
        let p2 = Profile::open_in_place(&prof_dir).expect("s22 reopen");
        let ok = ok1
            && ok2
            && p2.bytes(Role::Desktop) == a_bytes
            && p2.bytes(Role::Cursor) == b_bytes
            && p2.settings.cursor_enabled
            && p2.settings.cursor_size_px == 80;
        record(
            "V2_TWO_DISTINCT_GIFS_RELOAD_WITHOUT_ORIGINALS",
            ok,
            format!("commit={ok1}, toggle={ok2}, bothIntact={ok}"),
        );
    }

    // 23. V2_INVALID_RESET_AND_FAILED_SAVE_ISOLATION
    {
        let prof_dir = temp_dir.join("s23-profile");
        let d_bytes = make_solid_gif(52, 36, [0, 128, 128]);
        let c_bytes = make_solid_gif(40, 40, [75, 0, 130]);
        let mut p = Profile::open_in_place(&prof_dir).expect("s23 open");
        let _ = p.save(
            p.settings.clone(),
            Change::Import(PathBuf::from("d.gif"), d_bytes.clone()),
            Change::Import(PathBuf::from("c.gif"), c_bytes.clone()),
        );
        let invalid_rej = p
            .save(
                p.settings.clone(),
                Change::Import(PathBuf::from("bad.gif"), b"GIF89a_BAD".to_vec()),
                Change::Keep,
            )
            .is_err();
        let kept_after_invalid = p.bytes(Role::Desktop) == d_bytes;

        let reset_ok = p
            .save(p.settings.clone(), Change::Default, Change::Keep)
            .is_ok()
            && p.settings.gif_path.is_empty()
            && p.settings.desktop_managed_asset.is_empty()
            && p.bytes(Role::Desktop) == DEFAULT
            && p.bytes(Role::Cursor) == c_bytes;

        // Corrupt managed cursor file on disk -> falls back cleanly to DEFAULT
        let cur_managed = p.root().join(&p.settings.cursor_managed_asset);
        let _ = fs::write(&cur_managed, b"corrupt-managed-bytes");
        let fallback_ok = p.bytes(Role::Cursor) == DEFAULT;

        record(
            "V2_INVALID_RESET_AND_FAILED_SAVE_ISOLATION",
            invalid_rej && kept_after_invalid && reset_ok && fallback_ok,
            format!(
                "invalidRej={invalid_rej}, kept={kept_after_invalid}, reset={reset_ok}, corruptFallback={fallback_ok}"
            ),
        );
    }

    // 24. V2_INDEPENDENT_TOGGLES_INCLUDING_BOTH_OFF
    {
        let prof_dir = temp_dir.join("s24-profile");
        let mut p = Profile::open_in_place(&prof_dir).expect("s24 open");
        let both_off = Settings {
            desktop_enabled: false,
            cursor_enabled: false,
            cursor_size_px: 999,
            cursor_offset_x_px: -999,
            cursor_offset_y_px: 999,
            cursor_lag_ms: 1,
            cursor_hide_on_fullscreen: false,
            ..Settings::default()
        };
        let _ = p.save(both_off, Change::Keep, Change::Keep);
        let p2 = Profile::open_in_place(&prof_dir).expect("s24 reopen");
        let ok = !p2.settings.desktop_enabled
            && !p2.settings.cursor_enabled
            && p2.settings.cursor_size_px == 256
            && p2.settings.cursor_offset_x_px == -320
            && p2.settings.cursor_offset_y_px == 320
            && p2.settings.cursor_lag_ms == 20
            && !p2.settings.cursor_hide_on_fullscreen;
        record(
            "V2_INDEPENDENT_TOGGLES_INCLUDING_BOTH_OFF",
            ok,
            format!(
                "bothOff={}, size={}, off=({},{}), lag={}",
                !p2.settings.desktop_enabled && !p2.settings.cursor_enabled,
                p2.settings.cursor_size_px,
                p2.settings.cursor_offset_x_px,
                p2.settings.cursor_offset_y_px,
                p2.settings.cursor_lag_ms
            ),
        );
    }

    // 25. V2_DRAFT_TRAY_SYNC_LIVE_CURSOR_AND_REVERT
    {
        let prof_dir = temp_dir.join("s25-profile");
        let staged_desk = temp_dir.join("s25-staged-desk.gif");
        let drop_cur = temp_dir.join("s25-drop-cur.gif");
        let _ = fs::write(&staged_desk, make_solid_gif(54, 34, [46, 139, 87]));
        let _ = fs::write(&drop_cur, make_solid_gif(38, 26, [218, 112, 214]));

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let init_s = Settings {
            desktop_enabled: true,
            cursor_enabled: true,
            click_through: true,
            topmost: true,
            size_px: 72,
            cursor_size_px: 64,
            cursor_offset_x_px: 16,
            cursor_offset_y_px: 16,
            ..Settings::default()
        };
        let _ = prof.save(init_s, Change::Keep, Change::Keep);

        let now = Instant::now();
        let mut ctrl = Controller::new(prof, real_displays.clone(), (300, 300), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        let _ = ctrl.tick(now, (300, 300), &mut ui);

        // Open draft with unsaved desktop & cursor edits + staged desktop pick
        let mut draft = ctrl.profile.settings.clone();
        draft.size_px = 180;
        draft.cursor_size_px = 112;
        draft.cursor_offset_x_px = -30;
        draft.cursor_offset_y_px = 48;
        ctrl.handle_ui_action(Action::Draft(draft), &mut ui, &mut tray, now);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, staged_desk.clone(), false),
            &mut ui,
            &mut tray,
            now,
        );
        let staged_ok =
            wait_decoder_done(&mut ctrl, &mut ui, Role::Desktop, Duration::from_secs(3))
                && matches!(ctrl.slots[0].change, Change::Import(_, _));
        let _ = ctrl.tick(Instant::now(), (300, 300), &mut ui);
        let live_before_drop = ctrl
            .cursor_sprite
            .as_ref()
            .and_then(|s| s.pose())
            .is_some_and(|p| p.size.1 == 112 && p.pos == (270, 348));

        // Tray toggles preserve unsaved drafts & staged desktop pick
        ctrl.handle_tray_command(
            TrayCommand::ToggleDesktopEnabled(false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        ctrl.handle_tray_command(
            TrayCommand::ToggleClickThrough(false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        ctrl.handle_tray_command(
            TrayCommand::ToggleTopmost(false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let tray_preserve = !ctrl.profile.settings.desktop_enabled
            && !ctrl.profile.settings.click_through
            && !ctrl.profile.settings.topmost
            && ctrl.desktop_sprite.is_none()
            && matches!(ctrl.slots[0].change, Change::Import(_, _))
            && ctrl.draft.as_ref().is_some_and(|d| {
                !d.desktop_enabled
                    && !d.click_through
                    && !d.topmost
                    && d.size_px == 180
                    && d.cursor_size_px == 112
            });

        // Drop cursor GIF while live preview active -> updates cursor GIF & keeps live size/offset
        ctrl.handle_ui_action(
            Action::Select(Role::Cursor, drop_cur.clone(), true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let drop_cur_ok =
            wait_decoder_done(&mut ctrl, &mut ui, Role::Cursor, Duration::from_secs(3));
        let _ = ctrl.tick(Instant::now(), (300, 300), &mut ui);
        let drop_live_ok = drop_cur_ok
            && ctrl.slots[1].saved.animation.orig_width == 38
            && ctrl
                .cursor_sprite
                .as_ref()
                .and_then(|s| s.pose())
                .is_some_and(|p| p.size.1 == 112 && p.pos == (270, 348));

        // Tray cursor toggle off -> authoritative, then on -> restores live preview
        ctrl.handle_tray_command(
            TrayCommand::ToggleCursorEnabled(false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let cur_off_ok = ctrl.cursor_sprite.is_none();
        ctrl.handle_tray_command(
            TrayCommand::ToggleCursorEnabled(true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let _ = ctrl.tick(Instant::now(), (300, 300), &mut ui);
        let cur_on_ok = ctrl
            .cursor_sprite
            .as_ref()
            .and_then(|s| s.pose())
            .is_some_and(|p| p.size.1 == 112);

        // Cancel reverts live cursor preview to committed (64, +16, +16) while keeping dropped GIF & tray toggles
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, Instant::now());
        let _ = ctrl.tick(Instant::now(), (300, 300), &mut ui);
        let revert_ok = ctrl.draft.is_none()
            && matches!(ctrl.slots[0].change, Change::Keep)
            && ctrl.slots[1].saved.animation.orig_width == 38
            && ctrl
                .cursor_sprite
                .as_ref()
                .and_then(|s| s.pose())
                .is_some_and(|p| p.size.1 == 64 && p.pos == (316, 316));

        record(
            "V2_DRAFT_TRAY_SYNC_LIVE_CURSOR_AND_REVERT",
            staged_ok
                && live_before_drop
                && tray_preserve
                && drop_live_ok
                && cur_off_ok
                && cur_on_ok
                && revert_ok,
            format!(
                "staged={staged_ok}, live={live_before_drop}, trayPreserve={tray_preserve}, dropLive={drop_live_ok}, curOff={cur_off_ok}, curOn={cur_on_ok}, revert={revert_ok}"
            ),
        );
    }

    // 26. V2_REG_STAGED_BYTES_COMMIT_AND_RESET_RETAINS_COPY
    {
        let prof_dir = temp_dir.join("s26-profile");
        let src_gif = temp_dir.join("s26-pick.gif");
        let next_gif = temp_dir.join("s26-next.gif");
        let expected_bytes = make_solid_gif(50, 30, [100, 149, 237]);
        let next_bytes = make_solid_gif(42, 42, [255, 127, 80]);
        let _ = fs::write(&src_gif, &expected_bytes);
        let _ = fs::write(&next_gif, &next_bytes);

        let prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut ctrl = Controller::new(
            prof,
            real_displays.clone(),
            (100, 100),
            Instant::now(),
            true,
        )
        .unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, src_gif.clone(), false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let staged = wait_decoder_done(&mut ctrl, &mut ui, Role::Desktop, Duration::from_secs(3));
        // Corrupt & move original BEFORE clicking Apply
        let _ = fs::write(&src_gif, b"CORRUPTED_AFTER_SELECTION");
        let _ = fs::rename(&src_gif, temp_dir.join("s26-pick.gif.moved"));
        let candidate = ctrl.profile.settings.clone();
        ctrl.handle_ui_action(
            Action::Apply(candidate, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let managed_rel = ctrl.profile.settings.desktop_managed_asset.clone();
        let managed_abs = ctrl.profile.root().join(&managed_rel);
        let exact_bytes_ok = staged
            && !managed_rel.is_empty()
            && fs::read(&managed_abs).ok().as_deref() == Some(expected_bytes.as_slice());

        // Reset clears metadata while retaining previous internal copy on disk
        ctrl.handle_ui_action(
            Action::Reset(Role::Desktop),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let cand2 = ctrl.profile.settings.clone();
        ctrl.handle_ui_action(
            Action::Apply(cand2, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let reset_retains = ctrl.profile.settings.gif_path.is_empty()
            && ctrl.profile.settings.desktop_managed_asset.is_empty()
            && ctrl.profile.bytes(Role::Desktop) == DEFAULT
            && managed_abs.is_file();

        // Subsequent replacement succeeds cleanly
        let replaced_ok = ctrl
            .profile
            .save(
                ctrl.profile.settings.clone(),
                Change::Import(next_gif, next_bytes.clone()),
                Change::Keep,
            )
            .is_ok()
            && ctrl.profile.bytes(Role::Desktop) == next_bytes;

        record(
            "V2_REG_STAGED_BYTES_COMMIT_AND_RESET_RETAINS_COPY",
            exact_bytes_ok && reset_retains && replaced_ok,
            format!(
                "exactBytes={exact_bytes_ok}, resetRetains={reset_retains}, replaced={replaced_ok}"
            ),
        );
    }

    // 27. V2_REG_SETTINGS_BACKUP_FLUSH_AND_TRANSIENT_RECOVERY
    {
        let prof_dir = temp_dir.join("s27-profile");
        let mut p = Profile::open_in_place(&prof_dir).unwrap();
        let s1 = Settings {
            size_px: 110,
            click_through: false,
            cursor_enabled: true,
            ..Settings::default()
        };
        let s2 = Settings {
            size_px: 140,
            click_through: true,
            cursor_enabled: false,
            ..Settings::default()
        };
        let _ = p.save(s1, Change::Keep, Change::Keep);
        let _ = p.save(s2, Change::Keep, Change::Keep);
        let bak_path = prof_dir.join("settings.json.bak");
        let primary_path = prof_dir.join("settings.json");
        let bak_created = bak_path.is_file();

        // Corrupt primary -> recovers s1 from .bak
        let _ = fs::write(&primary_path, "{ corrupt json");
        let from_bak = Profile::open_in_place(&prof_dir).unwrap();
        let bak_recovered = !from_bak.first_run
            && from_bak.settings.size_px == 110
            && !from_bak.settings.click_through
            && from_bak.settings.cursor_enabled;

        // Re-corrupt primary and save s3 -> must NOT clobber valid .bak
        let _ = fs::write(&primary_path, "{ corrupt json again");
        let mut p_save = Profile::open_in_place(&prof_dir).unwrap();
        let _ = fs::write(&primary_path, "{ corrupt before save");
        let s3 = Settings {
            size_px: 160,
            click_through: true,
            cursor_enabled: true,
            ..Settings::default()
        };
        let _ = p_save.save(s3, Change::Keep, Change::Keep);
        let bak_text = fs::read_to_string(&bak_path).unwrap_or_default();
        let bak_preserved = bak_text.contains("\"SizePx\": 110");

        // Exclusive lock on primary -> falls back to .bak without altering primary
        let excl_lock = OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&primary_path)
            .ok();
        let locked_open = Profile::open_in_place(&prof_dir).ok();
        let excl_ok = excl_lock.is_some()
            && locked_open
                .as_ref()
                .is_some_and(|lp| lp.settings.size_px == 110);
        drop(excl_lock);
        let primary_intact = Profile::open_in_place(&prof_dir)
            .ok()
            .is_some_and(|lp| lp.settings.size_px == 160);

        record(
            "V2_REG_SETTINGS_BACKUP_FLUSH_AND_TRANSIENT_RECOVERY",
            bak_created && bak_recovered && bak_preserved && excl_ok && primary_intact,
            format!(
                "bak={bak_created}, recover={bak_recovered}, preserved={bak_preserved}, exclLock={excl_ok}, intact={primary_intact}"
            ),
        );
    }

    // 28. V2_CURSOR_POSITION_NEGATIVE_COORDS_AND_DPI
    {
        let sq_bytes = Arc::new(make_solid_gif(32, 32, [0, 255, 255]));
        let sq_media = Arc::new(
            Media::decode(&Source::Captured(sq_bytes), Role::Cursor, 64, || false).unwrap(),
        );
        let neg_mon = make_display(
            r"\\.\DISPLAY_NEG",
            Area {
                left: -1920,
                top: -200,
                right: 0,
                bottom: 880,
            },
            Area {
                left: -1920,
                top: -200,
                right: 0,
                bottom: 840,
            },
            144,
            144,
        );
        let pri_mon = make_display(
            r"\\.\DISPLAY_PRI",
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            60,
            96,
        );
        let synth = vec![pri_mon, neg_mon];
        let s = Settings {
            cursor_enabled: true,
            cursor_size_px: 64,
            cursor_offset_x_px: -20,
            cursor_offset_y_px: 12,
            cursor_follow_mode: CursorFollowMode::Instant,
            ..Settings::default()
        };
        let mut t = Instant::now();
        let mut follower = Follower::new((-500, -100), &s, t);
        let mut sprite = Sprite::new_hidden(&sq_media, t);

        let m_neg = motion::under(&synth, (-500, -100));
        let (p1, fl1, iv1) = follower.step((-500, -100), &s, 0.016, t, m_neg.hz);
        let _ = sprite.draw(
            t,
            &sq_media,
            Pose {
                pos: p1,
                size: (64, 64),
                visible: 64,
                flip: fl1,
                pass: true,
                top: true,
            },
            iv1,
        );
        let r_neg = sprite.hwnd().and_then(window_rect).unwrap();
        let neg_ok = m_neg.info.id == r"\\.\DISPLAY_NEG"
            && (m_neg.scale_x() - 1.5).abs() < 0.01
            && r_neg.left == -520
            && r_neg.top == -88
            && r_neg.width() == 64
            && r_neg.height() == 64;

        t += Duration::from_millis(16);
        let m_pri = motion::under(&synth, (400, 300));
        let (p2, fl2, iv2) = follower.step((400, 300), &s, 0.016, t, m_pri.hz);
        let _ = sprite.draw(
            t,
            &sq_media,
            Pose {
                pos: p2,
                size: (64, 64),
                visible: 64,
                flip: fl2,
                pass: true,
                top: true,
            },
            iv2,
        );
        let r_pri = sprite.hwnd().and_then(window_rect).unwrap();
        let pri_ok = m_pri.info.id == r"\\.\DISPLAY_PRI"
            && (m_pri.scale_x() - 1.0).abs() < 0.01
            && r_pri.left == 380
            && r_pri.top == 312
            && r_pri.width() == 64
            && r_pri.height() == 64;

        record(
            "V2_CURSOR_POSITION_NEGATIVE_COORDS_AND_DPI",
            neg_ok && pri_ok,
            format!(
                "neg=({},{},{}x{},ok={neg_ok}), pri=({},{},{}x{},ok={pri_ok})",
                r_neg.left,
                r_neg.top,
                r_neg.width(),
                r_neg.height(),
                r_pri.left,
                r_pri.top,
                r_pri.width(),
                r_pri.height()
            ),
        );
    }

    // 29. V2_CURSOR_SMOOTH_FLIP_FULLSCREEN_AND_STYLES
    {
        let mut s = Settings {
            cursor_enabled: true,
            cursor_size_px: 48,
            cursor_offset_x_px: 16,
            cursor_offset_y_px: 16,
            cursor_follow_mode: CursorFollowMode::Smooth,
            cursor_lag_ms: 120,
            cursor_facing_mode: CursorFacingMode::Fixed,
            cursor_original_facing: SourceFacing::Right,
            cursor_hide_on_fullscreen: true,
            ..Settings::default()
        };
        let mut t = Instant::now();
        let mut follower = Follower::new((100, 100), &s, t);
        let mut sprite = Sprite::new_hidden(&default_media, t);
        let (w, h) = fit(default_media.aspect(), 48, CURSOR_MAX_WIDTH_PX);
        let (p0, fl0, iv0) = follower.step((100, 100), &s, 0.016, t, 60);
        let _ = sprite.draw(
            t,
            &default_media,
            Pose {
                pos: p0,
                size: (w, h),
                visible: h,
                flip: fl0,
                pass: true,
                top: true,
            },
            iv0,
        );
        let hwnd = sprite.hwnd().unwrap();
        let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        let styles_ok = (ex & WS_EX_TRANSPARENT) != 0
            && (ex & WS_EX_TOOLWINDOW) != 0
            && (ex & WS_EX_NOACTIVATE) != 0
            && (ex & WS_EX_LAYERED) != 0
            && (ex & WS_EX_TOPMOST) != 0
            && unsafe { SendMessageW(hwnd, WM_NCHITTEST, 0, 0) } == HTTRANSPARENT as isize;

        // Smooth follow convergence
        t += Duration::from_millis(16);
        let _ = follower.step((500, 100), &s, 0.016, t, 60);
        let after_one_x = follower.position().0;
        for _ in 0..60 {
            t += Duration::from_millis(16);
            let _ = follower.step((500, 100), &s, 0.016, t, 60);
        }
        let settled_x = follower.position().0;
        let smooth_ok =
            after_one_x > 116.5 && after_one_x < 400.0 && (settled_x - 516.0).abs() < 1.0;

        // Fixed never flips
        t += Duration::from_millis(16);
        let (_, flip_fixed, _) = follower.step((200, 100), &s, 0.016, t, 60);
        let fixed_ok = !flip_fixed;

        // FlipOnHorizontalMove + 3px jitter + OriginalFacing Right/Left
        s.cursor_facing_mode = CursorFacingMode::FlipOnHorizontalMove;
        s.cursor_original_facing = SourceFacing::Right;
        t += Duration::from_millis(16);
        let (_, flip_r, _) = follower.step((220, 100), &s, 0.016, t, 60);
        t += Duration::from_millis(16);
        let (_, flip_jitter, _) = follower.step((218, 100), &s, 0.016, t, 60);
        t += Duration::from_millis(16);
        let (_, flip_l, _) = follower.step((200, 100), &s, 0.016, t, 60);
        s.cursor_original_facing = SourceFacing::Left;
        t += Duration::from_millis(16);
        let (_, flip_ll, _) = follower.step((200, 100), &s, 0.016, t, 60);
        t += Duration::from_millis(16);
        let (_, flip_lr, _) = follower.step((230, 100), &s, 0.016, t, 60);
        let flip_ok = !flip_r && !flip_jitter && flip_l && !flip_ll && flip_lr;

        // Fullscreen hide & optional disable via Controller
        let prof_dir = temp_dir.join("s29-profile");
        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let _ = prof.save(s.clone(), Change::Keep, Change::Keep);
        let mut ctrl = Controller::new(prof, real_displays.clone(), (100, 100), t, true).unwrap();
        let mut ui = Ui::new();
        let _ = ctrl.tick(t, (100, 100), &mut ui);
        ctrl.check_fullscreen(Some(primary_mon.area));
        let fs_hide = ctrl.cursor_hidden_fs;
        let mut s_off = s.clone();
        s_off.cursor_hide_on_fullscreen = false;
        let mut tray = None;
        ctrl.handle_ui_action(Action::Draft(s_off), &mut ui, &mut tray, t);
        ctrl.check_fullscreen(Some(primary_mon.area));
        let fs_opt_off = !ctrl.cursor_hidden_fs;
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, t);
        ctrl.check_fullscreen(Some(primary_mon.area));
        let fs_rehidden = ctrl.cursor_hidden_fs;
        ctrl.check_fullscreen(None);
        let fs_resumed = fs_rehidden && !ctrl.cursor_hidden_fs;

        record(
            "V2_CURSOR_SMOOTH_FLIP_FULLSCREEN_AND_STYLES",
            styles_ok && smooth_ok && fixed_ok && flip_ok && fs_hide && fs_opt_off && fs_resumed,
            format!(
                "styles={styles_ok}, smooth={smooth_ok}, fixed={fixed_ok}, flip={flip_ok}, fsHide={fs_hide}, fsOff={fs_opt_off}, fsResume={fs_resumed}"
            ),
        );
    }

    // 30. V2_REG_CURSOR_EXTREME_WIDTH_PROPORTIONAL_SCALE
    {
        let (w16, h16) = fit(16.0, 256, CURSOR_MAX_WIDTH_PX);
        let (wu, hu) = fit(2000.0, 256, CURSOR_MAX_WIDTH_PX);
        let (wn, hn) = fit(2.0, 64, CURSOR_MAX_WIDTH_PX);
        let ok = w16 == 1024 && h16 == 64 && wu == 1024 && hu == 1 && wn == 128 && hn == 64;
        record(
            "V2_REG_CURSOR_EXTREME_WIDTH_PROPORTIONAL_SCALE",
            ok,
            format!("16:1={w16}x{h16}, ultra={wu}x{hu}, normal={wn}x{hn}"),
        );
    }

    // 31. PAUSED_MOVEMENT_ANIMATION_CONTINUITY
    {
        let mon = make_display(
            r"\\.\DISPLAY_PAUSE",
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            60,
            96,
        );
        let s = Settings {
            mode: WalkMode::CustomSegment,
            custom_left_px: 100,
            custom_right_px: 500,
            custom_baseline_y_px: 400,
            size_px: 96,
            speed_px_per_sec: 160.0,
            ..Settings::default()
        };
        let l = desktop(&mon, &s, default_media.aspect());
        let mut w = Walker::default();
        w.reset(l, true);
        let mut t = Instant::now();
        let mut sprite = Sprite::new_hidden(&default_media, t);
        for _ in 0..2 {
            t += Duration::from_millis(50);
            let (x, fl) = w.step(l, &s, 0.05, false);
            let _ = sprite.draw(
                t,
                &default_media,
                Pose {
                    pos: (x, l.y),
                    size: (l.width, l.height),
                    visible: l.visible,
                    flip: fl,
                    pass: true,
                    top: true,
                },
                Duration::from_millis(16),
            );
        }
        let pos_pause = w.x();
        let facing_pause = w.facing_right();
        let bounces_pause = w.bounces;
        let mut paused_frames = HashSet::from([sprite.frame_index()]);
        let mut pos_fixed = true;
        let mut facing_fixed = true;
        let mut no_bounces = true;
        for _ in 0..40 {
            t += Duration::from_millis(50);
            let (x, fl) = w.step(l, &s, 0.05, true);
            let _ = sprite.draw(
                t,
                &default_media,
                Pose {
                    pos: (x, l.y),
                    size: (l.width, l.height),
                    visible: l.visible,
                    flip: fl,
                    pass: true,
                    top: true,
                },
                Duration::from_millis(16),
            );
            paused_frames.insert(sprite.frame_index());
            if (w.x() - pos_pause).abs() > 1e-6 {
                pos_fixed = false;
            }
            if w.facing_right() != facing_pause {
                facing_fixed = false;
            }
            if w.bounces != bounces_pause {
                no_bounces = false;
            }
            if paused_frames.len() >= 3 && sprite.frame_index() != 0 {
                break;
            }
        }
        let frame_at_resume = sprite.frame_index();
        let n_frames = default_media.animation.frames.len();
        let expected_next = (frame_at_resume + 1) % n_frames;
        t += Duration::from_millis(50);
        let (xr, flr) = w.step(l, &s, 0.05, false);
        let _ = sprite.draw(
            t,
            &default_media,
            Pose {
                pos: (xr, l.y),
                size: (l.width, l.height),
                visible: l.visible,
                flip: flr,
                pass: true,
                top: true,
            },
            Duration::from_millis(16),
        );
        let resume_pos_ok = (w.x() - (pos_pause + 8.0)).abs() < 1e-6;
        let resume_cont_ok =
            sprite.frame_index() == frame_at_resume || sprite.frame_index() == expected_next;

        // Bounds shrink while paused clamps X without flipping or bouncing
        let shrunk_right = (l.left + l.width as i32 + 10).max((w.x().floor() as i32) - 20);
        let mut shrunk_s = s.clone();
        shrunk_s.custom_right_px = shrunk_right;
        let l_shrunk = desktop(&mon, &shrunk_s, default_media.aspect());
        let expected_clamped = (l_shrunk.right - l_shrunk.width as i32).max(l_shrunk.left);
        let f_before = w.facing_right();
        let b_before = w.bounces;
        let _ = w.step(l_shrunk, &shrunk_s, 0.05, true);
        let clamp_ok = (w.x() - f64::from(expected_clamped)).abs() < 1e-6
            && w.facing_right() == f_before
            && w.bounces == b_before;

        record(
            "PAUSED_MOVEMENT_ANIMATION_CONTINUITY",
            paused_frames.len() > 1
                && pos_fixed
                && facing_fixed
                && no_bounces
                && resume_pos_ok
                && resume_cont_ok
                && clamp_ok,
            format!(
                "pausedFrames={}, posFixed={pos_fixed}, facingFixed={facing_fixed}, noBounces={no_bounces}, resumePos={resume_pos_ok}, clamp={clamp_ok}",
                paused_frames.len()
            ),
        );
    }

    // 32. Preview capture and startup safety (sandboxed, never writes real Registry)
    {
        let preview_png = temp_dir.join("preview.png");
        let preview_cursor_png = temp_dir.join("preview-cursor.png");
        let code = crate::app::run_preview(Some(&preview_png));
        let d_bytes = fs::read(&preview_png).unwrap_or_default();
        let c_bytes = fs::read(&preview_cursor_png).unwrap_or_default();
        let preview_ok = code == 0
            && d_bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            && c_bytes.starts_with(b"\x89PNG\r\n\x1a\n")
            && d_bytes.len() > 2048
            && c_bytes.len() > 2048;

        // Self-test uses injected mock startup hook (never touches real Registry).
        let prod = temp_dir.join("s32-prod");
        let prof = Profile::open_in_place(&prod).unwrap();
        let mut ctrl = Controller::new(
            prof,
            real_displays.clone(),
            (100, 100),
            Instant::now(),
            true,
        )
        .unwrap();
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<bool>::new()));
        let fail_next = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let calls = calls.clone();
            let fail_next = fail_next.clone();
            ctrl.set_startup_sync(move |enabled| {
                calls.lock().unwrap().push(enabled);
                if fail_next.load(std::sync::atomic::Ordering::Acquire) {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "mock denied",
                    ))
                } else {
                    Ok(())
                }
            });
        }
        let mut ui = Ui::new();
        let mut tray = None;

        // Unchanged Apply does not invoke hook.
        let unchanged = ctrl.profile.settings.clone();
        ctrl.handle_ui_action(
            Action::Apply(unchanged, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let unchanged_ok = calls.lock().unwrap().is_empty();

        // Changed Apply invokes hook once and reports clean status.
        let mut enable = ctrl.profile.settings.clone();
        enable.start_with_windows = true;
        ctrl.handle_ui_action(
            Action::Apply(enable, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let enable_ok = ctrl.profile.settings.start_with_windows
            && *calls.lock().unwrap() == vec![true]
            && ctrl.last_status.as_deref() == Some("已套用設定");

        // Failing hook reverts start_with_windows consistently in memory and on disk.
        fail_next.store(true, std::sync::atomic::Ordering::Release);
        let mut disable = ctrl.profile.settings.clone();
        disable.start_with_windows = false;
        ctrl.handle_ui_action(
            Action::Apply(disable, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        let reloaded = Profile::open_in_place(&prod).unwrap();
        let revert_ok = ctrl.profile.settings.start_with_windows
            && reloaded.settings.start_with_windows
            && *calls.lock().unwrap() == vec![true, false]
            && ctrl
                .last_status
                .as_deref()
                .is_some_and(|m| m.contains("開機啟動選項已還原"));

        let startup_ok = unchanged_ok && enable_ok && revert_ok;
        record(
            "PREVIEW_CAPTURE_AND_STARTUP_SAFETY",
            preview_ok && startup_ok,
            format!(
                "previewCode={code}, deskPng={}B, curPng={}B, startupSafe={startup_ok}",
                d_bytes.len(),
                c_bytes.len()
            ),
        );
    }

    // 33. CURSOR_PACING_SYNTHETIC_MIXED_RATE_SWITCH_IDLE_SMOOTH
    {
        let mon60 = make_display(
            r"\\.\SYN60",
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            60,
            96,
        );
        let mon144 = make_display(
            r"\\.\SYN144",
            Area {
                left: 1920,
                top: 0,
                right: 4480,
                bottom: 1440,
            },
            Area {
                left: 1920,
                top: 0,
                right: 4480,
                bottom: 1400,
            },
            144,
            96,
        );
        let mon240 = make_display(
            r"\\.\SYN240",
            Area {
                left: 4480,
                top: 0,
                right: 8320,
                bottom: 2160,
            },
            Area {
                left: 4480,
                top: 0,
                right: 8320,
                bottom: 2112,
            },
            240,
            144,
        );
        let mixed = vec![mon60, mon144, mon240];

        let fallback_ok = normalize_refresh_hz(0) == 60
            && normalize_refresh_hz(1) == 60
            && normalize_refresh_hz(-10) == 60
            && normalize_refresh_hz(240) == 240;

        let mut pacer = DeterministicPacer::default();
        pacer.reset(100, 100, 60);
        let m60 = motion::under(&mixed, (120, 100));
        let iv60 =
            pacer.compute_next_interval_ms(0.016, 120, 100, m60.hz as i32, true, f64::INFINITY);
        let rate60_ok =
            !pacer.is_idle && pacer.active_hz == 60 && (iv60 - 1000.0 / 60.0).abs() < 0.05;

        let m144 = motion::under(&mixed, (2500, 300));
        let iv144 =
            pacer.compute_next_interval_ms(0.007, 2500, 300, m144.hz as i32, true, f64::INFINITY);
        let rate144_ok =
            !pacer.is_idle && pacer.active_hz == 144 && (iv144 - 1000.0 / 144.0).abs() < 0.05;

        let m240 = motion::under(&mixed, (5000, 500));
        let iv240 =
            pacer.compute_next_interval_ms(0.004, 5000, 500, m240.hz as i32, true, f64::INFINITY);
        let rate240_ok =
            !pacer.is_idle && pacer.active_hz == 240 && (iv240 - 1000.0 / 240.0).abs() < 0.05;

        // Smooth settling keeps 240Hz until settled
        let smooth_s = Settings {
            cursor_follow_mode: CursorFollowMode::Smooth,
            cursor_lag_ms: 80,
            cursor_offset_x_px: 16,
            cursor_offset_y_px: 16,
            ..Settings::default()
        };
        let mut t = Instant::now();
        let mut smooth_f = Follower::new((5000, 500), &smooth_s, t);
        pacer.reset(5000, 500, 240);
        let step_dt = 1.0 / 240.0;
        let _ = smooth_f.step((5200, 500), &smooth_s, step_dt, t, 240);
        let _ = pacer.compute_next_interval_ms(
            step_dt,
            5200,
            500,
            240,
            smooth_f.is_settled((5200, 500), &smooth_s),
            f64::INFINITY,
        );
        let mut stayed_active = true;
        let mut settle_steps = 0;
        while !smooth_f.is_settled((5200, 500), &smooth_s) && settle_steps < 400 {
            t += Duration::from_nanos(1_000_000_000 / 240);
            let _ = smooth_f.step((5200, 500), &smooth_s, step_dt, t, 240);
            let settled = smooth_f.is_settled((5200, 500), &smooth_s);
            let iv =
                pacer.compute_next_interval_ms(step_dt, 5200, 500, 240, settled, f64::INFINITY);
            if !settled && (pacer.is_idle || (iv - 1000.0 / 240.0).abs() > 0.05) {
                stayed_active = false;
            }
            settle_steps += 1;
        }
        let settled_ok =
            smooth_f.is_settled((5200, 500), &smooth_s) && settle_steps > 10 && stayed_active;

        let mut iv_idle = 0.0;
        for _ in 0..60 {
            iv_idle = pacer.compute_next_interval_ms(step_dt, 5200, 500, 240, true, f64::INFINITY);
        }
        let idle_ok = pacer.is_idle && (iv_idle - CURSOR_IDLE_MAX_INTERVAL_MS).abs() < 0.05;

        let iv_fast_gif = pacer.compute_next_interval_ms(0.020, 5200, 500, 240, true, 20.0);
        let fast_gif_ok = pacer.is_idle && (iv_fast_gif - 20.0).abs() < 0.05;

        let iv_wake = pacer.compute_next_interval_ms(0.033, 5201, 500, 240, true, f64::INFINITY);
        let wake_ok = !pacer.is_idle && (iv_wake - 1000.0 / 240.0).abs() < 0.05;

        record(
            "CURSOR_PACING_SYNTHETIC_MIXED_RATE_SWITCH_IDLE_SMOOTH",
            fallback_ok
                && rate60_ok
                && rate144_ok
                && rate240_ok
                && settled_ok
                && idle_ok
                && fast_gif_ok
                && wake_ok,
            format!(
                "60/144/240={rate60_ok}/{rate144_ok}/{rate240_ok}, smoothSettle={settled_ok}({settle_steps}), idle={iv_idle:.2}ms, fastGif={iv_fast_gif:.2}ms, wake={iv_wake:.2}ms"
            ),
        );
    }

    // 34. CURSOR_PACING_LIVE_MEASUREMENT_AND_CLOSE (Real measured hidden HighResTimer loop)
    {
        let timer = HighResTimer::new().expect("high res timer");
        let high_res = timer.is_high_resolution();
        let syn_mons = vec![
            make_display(
                r"\\.\LIVE60",
                Area {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                Area {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1040,
                },
                60,
                96,
            ),
            make_display(
                r"\\.\LIVE144",
                Area {
                    left: 1920,
                    top: 0,
                    right: 4480,
                    bottom: 1440,
                },
                Area {
                    left: 1920,
                    top: 0,
                    right: 4480,
                    bottom: 1400,
                },
                144,
                96,
            ),
            make_display(
                r"\\.\LIVE240",
                Area {
                    left: 4480,
                    top: 0,
                    right: 8320,
                    bottom: 2160,
                },
                Area {
                    left: 4480,
                    top: 0,
                    right: 8320,
                    bottom: 2112,
                },
                240,
                144,
            ),
        ];

        let live_s = Settings {
            cursor_enabled: true,
            cursor_follow_mode: CursorFollowMode::Instant,
            cursor_hide_on_fullscreen: true,
            cursor_size_px: 64,
            cursor_offset_x_px: 16,
            cursor_offset_y_px: 16,
            ..Settings::default()
        };
        let static_gif = Arc::new(
            Media::decode(
                &Source::Captured(Arc::new(make_solid_gif(32, 32, [64, 224, 208]))),
                Role::Cursor,
                64,
                || false,
            )
            .unwrap(),
        );
        let now0 = Instant::now();
        let mut follower = Follower::new((4600, 500), &live_s, now0);
        let mut sprite = Sprite::new_hidden(&static_gif, now0);
        let mut step_counter = 0i32;

        let measure_phase = |phase: u8,
                             warmup_ms: u64,
                             measure_ms: u64,
                             follower: &mut Follower,
                             sprite: &mut Sprite,
                             step_counter: &mut i32|
         -> (f64, u64, u64, u64) {
            let mut next_tick = Instant::now();
            let warm_end = next_tick + Duration::from_millis(warmup_ms);
            let total_end = warm_end + Duration::from_millis(measure_ms);
            let mut measured_start: Option<Instant> = None;
            let mut ticks = 0u64;
            let mut idle_ticks = 0u64;
            let mut reset_done = false;

            while Instant::now() < total_end {
                let now = Instant::now();
                if next_tick > now {
                    let wait_dur = (next_tick - now).min(total_end.saturating_duration_since(now));
                    if !wait_dur.is_zero() {
                        timer.wait(wait_dur);
                    }
                }
                let tick_now = Instant::now();
                if tick_now >= total_end {
                    break;
                }
                pump_messages();

                let delta = *step_counter % 40;
                *step_counter = step_counter.wrapping_add(1);
                let pt = match phase {
                    0 => (4600 + delta, 500), // 240Hz moving
                    1 => (2100 + delta, 500), // 144Hz moving
                    2 => (200 + delta, 500),  // 60Hz moving
                    _ => (4600, 500),         // 240Hz stationary
                };
                let mon = motion::under(&syn_mons, pt);
                let dt = sprite.delta(tick_now);
                let (pos, flip, iv) = follower.step_with_gif_due(
                    pt,
                    &live_s,
                    dt,
                    tick_now,
                    mon.hz,
                    sprite.next_gif_due(),
                );
                let _ = sprite.draw(
                    tick_now,
                    &static_gif,
                    Pose {
                        pos,
                        size: (64, 64),
                        visible: 64,
                        flip,
                        pass: true,
                        top: true,
                    },
                    iv,
                );

                if tick_now >= warm_end {
                    if !reset_done {
                        sprite.reset_window_counters();
                        measured_start = Some(tick_now);
                        reset_done = true;
                    }
                    ticks += 1;
                    if follower.is_idle() {
                        idle_ticks += 1;
                    }
                }

                if follower.is_idle() {
                    next_tick = tick_now + iv;
                } else {
                    let cand = next_tick + iv;
                    next_tick = if cand <= tick_now {
                        tick_now + iv
                    } else {
                        cand
                    };
                }
            }
            let elapsed = measured_start
                .map(|s| s.elapsed().as_secs_f64())
                .unwrap_or(measure_ms as f64 / 1000.0)
                .max(0.001);
            let (_, moves) = sprite.window_counters();
            (ticks as f64 / elapsed, ticks, idle_ticks, moves)
        };

        let (obs240, _, _, _) =
            measure_phase(0, 50, 350, &mut follower, &mut sprite, &mut step_counter);
        let (obs144, _, _, _) =
            measure_phase(1, 50, 350, &mut follower, &mut sprite, &mut step_counter);
        let (obs60, _, _, _) =
            measure_phase(2, 50, 350, &mut follower, &mut sprite, &mut step_counter);
        let (obs_idle, idle_total, idle_marked, stationary_moves) =
            measure_phase(3, 220, 350, &mut follower, &mut sprite, &mut step_counter);

        // Fullscreen hidden pauses callbacks & window moves
        sprite.hide();
        sprite.reset_window_counters();
        let hidden_ok = !sprite.is_visible();
        timer.wait(Duration::from_millis(80));
        pump_messages();
        let (hid_p, hid_m) = sprite.window_counters();

        // Close destroys native HWND cleanly
        let hwnd = sprite.hwnd().unwrap();
        drop(sprite);
        pump_messages();
        let destroyed_ok = unsafe { IsWindow(hwnd) == 0 };

        let rate240_ok = obs240 >= 150.0;
        let rate144_ok = obs144 >= 95.0 && obs144 < obs240 * 0.92;
        let rate60_ok = (40.0..=85.0).contains(&obs60) && obs60 < obs144 * 0.80;
        let idle_ok = obs_idle <= 55.0 && obs_idle < obs240 * 0.40 && idle_marked > 0;
        let stationary_ok = stationary_moves == 0;
        let close_ok = hidden_ok && hid_p == 0 && hid_m == 0 && destroyed_ok;

        record(
            "CURSOR_PACING_LIVE_MEASUREMENT_AND_CLOSE",
            high_res
                && rate240_ok
                && rate144_ok
                && rate60_ok
                && idle_ok
                && stationary_ok
                && close_ok,
            format!(
                "primaryHz={}, highRes={high_res}, 240={obs240:.1}cb/s, 144={obs144:.1}cb/s, 60={obs60:.1}cb/s, idle={obs_idle:.1}cb/s({idle_marked}/{idle_total}), stationaryMoves={stationary_moves}, fsHidden={hidden_ok}, destroyed={destroyed_ok}",
                primary_mon.hz
            ),
        );
    }

    let _ = recycle_path(&temp_dir);

    let _ = write_report(&report_path, &lines, passed, failed);
    if failed == 0 {
        0
    } else {
        1
    }
}

fn write_report(
    path: &Path,
    lines: &[String],
    passed: usize,
    failed: usize,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut out = lines.join("\n");
    out.push_str("\n------------------------------------------------------------\n");
    out.push_str(&format!(
        "SUMMARY: {passed} passed, {failed} failed — OVERALL: {}\n",
        if failed == 0 { "PASS" } else { "FAIL" }
    ));
    fs::write(path, out.as_bytes())
}
