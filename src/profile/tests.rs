use super::*;
use serde_json::json;

fn sandbox() -> PathBuf {
    static ID: AtomicU64 = AtomicU64::new(1);
    let base = std::env::temp_dir().join(format!(
        "gifwalker-profile-test-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos(),
        ID.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&base).unwrap();
    base.join("profile")
}

fn gif(index: u8) -> Vec<u8> {
    let mut bytes = DEFAULT_GIF.to_vec();
    bytes.pop();
    // A legal comment extension makes distinct, valid fixtures without extra assets.
    bytes.extend_from_slice(&[0x21, 0xfe, 1, index, 0, 0x3b]);
    bytes
}

fn import(i: u8) -> Change {
    Change::Import(PathBuf::from(format!("角色 {i}.gif")), gif(i))
}

#[test]
fn settings_schema_defaults_normalization_and_forward_compatibility() {
    let d = serde_json::to_value(Settings::default()).unwrap();
    assert_eq!(d.as_object().unwrap().len(), 27);
    assert_eq!(d["CustomBaselineYPx"], 600);
    assert_eq!(d["CursorOffsetXPx"], 16);
    assert_eq!(d["CursorOffsetYPx"], 16);
    assert_eq!(d["SpeedPxPerSec"], 80.0);
    let mut s = Settings::parse(
        "\u{feff}{\"gifpath\":null,\"mode\":1,\"CursorFollowMode\":\"smooth\",\"OriginalFacing\":1,\"CursorOriginalFacing\":42,\"CursorFacingMode\":\"FlipOnHorizontalMove\",\"SizePx\":1,\"CursorSizePx\":500,\"CursorLagMs\":999,\"CustomLeftPx\":12,\"CustomRightPx\":-4,\"VerticalOffsetPx\":-900,\"CursorOffsetXPx\":500,\"CursorOffsetYPx\":-500,\"NewKey\":{\"v\":7}}"
            .as_bytes(),
    )
    .unwrap();
    assert_eq!(s.mode, WalkMode::CustomSegment);
    assert_eq!(s.cursor_follow_mode, CursorFollowMode::Smooth);
    assert_eq!(s.original_facing, SourceFacing::Left);
    assert_eq!(s.cursor_original_facing, SourceFacing::Right);
    assert_eq!(s.cursor_facing_mode, CursorFacingMode::FlipOnHorizontalMove);
    assert_eq!(
        (s.size_px, s.cursor_size_px, s.cursor_lag_ms),
        (24, 256, 500)
    );
    assert_eq!((s.custom_left_px, s.custom_right_px), (-4, 12));
    assert_eq!(
        (
            s.vertical_offset_px,
            s.cursor_offset_x_px,
            s.cursor_offset_y_px
        ),
        (-320, 320, -320)
    );
    s.speed_px_per_sec = f64::NAN;
    s.normalize();
    assert_eq!(s.speed_px_per_sec, 80.0);
    let serialized = serde_json::to_value(s).unwrap();
    assert_eq!(serialized["NewKey"], json!({"v":7}));
    assert_eq!(serialized["Mode"], "CustomSegment");
}

#[test]
fn existing_profile_both_roles_missing_original_preserves_managed_assets_and_extra() {
    let dir = sandbox();
    fs::create_dir_all(dir.join("assets")).unwrap();
    fs::write(dir.join("assets/desktop.gif"), gif(1)).unwrap();
    fs::write(dir.join("assets/cursor.gif"), gif(2)).unwrap();
    let missing_orig = dir
        .join("missing")
        .join("小寵物.gif")
        .to_string_lossy()
        .into_owned();
    let raw = serde_json::to_vec(&json!({
        "GifPath": missing_orig,
        "DesktopManagedAsset": "assets/desktop.gif",
        "CursorManagedAsset": "assets/cursor.gif",
        "CursorEnabled": true,
        "Addon": {"v": "文字"}
    }))
    .unwrap();
    fs::write(dir.join(PRIMARY), &raw).unwrap();
    let mut p = Profile::open_in_place(&dir).unwrap();
    assert!(!p.first_run);
    assert_eq!(p.bytes(Role::Desktop), gif(1));
    assert_eq!(p.bytes(Role::Cursor), gif(2));
    assert_eq!(p.settings.desktop_managed_asset, "assets/desktop.gif");
    let next = Settings {
        start_with_windows: true,
        desktop_enabled: false,
        cursor_enabled: false,
        ..Settings::default()
    };
    p.save(next, Change::Keep, Change::Keep).unwrap();
    let p = Profile::open_in_place(&dir).unwrap();
    assert!(
        !p.first_run
            && !p.settings.desktop_enabled
            && !p.settings.cursor_enabled
            && p.settings.start_with_windows
    );
    assert_eq!(p.bytes(Role::Desktop), gif(1));
    assert_eq!(p.settings.extra["Addon"]["v"], "文字");
    assert_eq!(p.settings.gif_path, missing_orig);
}

#[test]
fn corrupt_primary_backup_recovery_keeps_previous_assets() {
    let dir = sandbox();
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join(PRIMARY), b"{invalid").unwrap();
    fs::write(dir.join(BACKUP), br#"{"SizePx":112}"#).unwrap();
    let mut p = Profile::open_in_place(&dir).unwrap();
    assert!(!p.first_run);
    assert_eq!(p.settings.size_px, 112);
    p.save(p.settings.clone(), import(1), import(2)).unwrap();
    let before = fs::read(dir.join(PRIMARY)).unwrap();
    p.save(p.settings.clone(), import(3), Change::Default)
        .unwrap();
    assert_eq!(fs::read(dir.join(BACKUP)).unwrap(), before);
    fs::write(dir.join(PRIMARY), b"null").unwrap();
    let p = Profile::open_in_place(&dir).unwrap();
    assert_eq!(p.bytes(Role::Desktop), gif(1));
    assert_eq!(p.bytes(Role::Cursor), gif(2));
    assert_eq!(fs::read(dir.join(BACKUP)).unwrap(), before);
    assert_eq!(fs::read(dir.join(PRIMARY)).unwrap(), before);
}

#[test]
fn same_bytes_deduplicate_and_reset_does_not_change_other_role() {
    let dir = sandbox();
    let mut p = Profile::open_in_place(&dir).unwrap();
    p.save(p.settings.clone(), import(7), import(7)).unwrap();
    p.save(p.settings.clone(), import(7), Change::Keep).unwrap();
    assert_eq!(fs::read_dir(dir.join("assets")).unwrap().count(), 1);
    p.save(p.settings.clone(), Change::Default, Change::Keep)
        .unwrap();
    assert_eq!(p.bytes(Role::Desktop), DEFAULT_GIF);
    assert!(p.settings.gif_path.is_empty() && p.settings.desktop_managed_asset.is_empty());
    assert_eq!(p.bytes(Role::Cursor), gif(7));
    fs::write(dir.join(&p.settings.cursor_managed_asset), gif(9)).unwrap();
    assert_eq!(p.bytes(Role::Cursor), DEFAULT_GIF);
}

#[test]
fn failed_dual_import_and_failed_commit_preserve_active_generation() {
    let dir = sandbox();
    let mut p = Profile::open_in_place(&dir).unwrap();
    p.save(p.settings.clone(), import(1), import(2)).unwrap();
    let prev = p.settings.clone();
    let raw = fs::read(dir.join(PRIMARY)).unwrap();
    let invalid = Change::Import("broken.gif".into(), b"GIF89a".to_vec());
    assert!(p.save(prev.clone(), import(3), invalid).is_err());
    assert_eq!(fs::read_dir(dir.join("assets")).unwrap().count(), 2);
    let mut candidate = prev.clone();
    candidate.start_with_windows = true;
    #[cfg(windows)]
    let _lock = {
        use std::os::windows::fs::OpenOptionsExt;
        // Deny DELETE sharing so the final atomic rename fails, but reads still work.
        OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(dir.join(PRIMARY))
            .unwrap()
    };
    #[cfg(not(windows))]
    {
        candidate
            .extra
            .insert("TooLarge".to_owned(), json!("x".repeat(MAX_JSON as usize)));
    }
    assert!(p.save(candidate, import(3), import(4)).is_err());
    assert_eq!(p.settings, prev);
    assert_eq!(fs::read(dir.join(PRIMARY)).unwrap(), raw);
    assert_eq!(p.bytes(Role::Desktop), gif(1));
    assert_eq!(p.bytes(Role::Cursor), gif(2));
}

#[test]
fn legacy_import_and_invalid_managed_do_not_escape() {
    let dir = sandbox();
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("圖 有空格.gif");
    fs::write(&path, gif(5)).unwrap();
    fs::write(
        dir.join(PRIMARY),
        json!({"GifPath":path,"CursorGifPath":path,"CursorManagedAsset":"assets/../圖 有空格.gif"})
            .to_string(),
    )
    .unwrap();
    let p = Profile::open_in_place(&dir).unwrap();
    assert_eq!(p.bytes(Role::Desktop), gif(5));
    assert_eq!(p.bytes(Role::Cursor), DEFAULT_GIF);
    assert!(managed(&dir, "assets/a.gif:alternate.gif").is_none());
    assert!(managed(&dir, "assets/../foo.gif").is_none());
}

#[test]
fn valid_gif_matches_decoder_framing_for_truncated_and_trailing_extensions() {
    use crate::gif_decode::decode_scaled_reader;

    // Build a minimal valid 2x2 GIF ending in 0x00, 0x3B.
    let mut valid = Vec::new();
    {
        let mut enc = gif::Encoder::new(&mut valid, 2, 2, &[0, 0, 0, 255, 0, 0]).unwrap();
        let frame = gif::Frame::from_indexed_pixels(2, 2, vec![1; 4], None);
        enc.write_frame(&frame).unwrap();
    }
    assert_eq!(valid.last(), Some(&0x3B));
    assert_eq!(valid.get(valid.len() - 2), Some(&0x00));

    // 1. Standard GIF with trailer -> accepted by both.
    assert!(valid_gif(&valid));
    assert!(decode_scaled_reader(valid.as_slice(), 8).is_ok());

    // 2. Truncated right after complete image sub-block terminator (missing only 0x3B) -> accepted by both.
    let without_trailer = valid[..valid.len() - 1].to_vec();
    assert!(valid_gif(&without_trailer));
    assert!(decode_scaled_reader(without_trailer.as_slice(), 8).is_ok());

    // 3. Valid comment extension WITH trailer -> accepted by both.
    let mut comment_with_trailer = without_trailer.clone();
    comment_with_trailer.extend_from_slice(&[0x21, 0xFE, 0x01, b'A', 0x00, 0x3B]);
    assert!(valid_gif(&comment_with_trailer));
    assert!(decode_scaled_reader(comment_with_trailer.as_slice(), 8).is_ok());

    // 4. Trailing Graphic Control Extension without trailer -> rejected by both.
    let mut trailing_gce = without_trailer.clone();
    trailing_gce.extend_from_slice(&[0x21, 0xF9, 0x04, 0x00, 0x05, 0x00, 0x00, 0x00]);
    assert!(!valid_gif(&trailing_gce));
    assert!(decode_scaled_reader(trailing_gce.as_slice(), 8).is_err());

    // 5. Trailing Comment Extension without trailer -> rejected by both.
    let mut trailing_comment = without_trailer.clone();
    trailing_comment.extend_from_slice(&[0x21, 0xFE, 0x01, b'A', 0x00]);
    assert!(!valid_gif(&trailing_comment));
    assert!(decode_scaled_reader(trailing_comment.as_slice(), 8).is_err());

    // 6. Trailing Application Extension without trailer -> rejected by both.
    let mut trailing_app = without_trailer.clone();
    trailing_app.extend_from_slice(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x00\x00\x00");
    assert!(!valid_gif(&trailing_app));
    assert!(decode_scaled_reader(trailing_app.as_slice(), 8).is_err());

    // 7. Missing image sub-block terminator -> rejected by both.
    let missing_term = valid[..valid.len() - 2].to_vec();
    assert!(!valid_gif(&missing_term));
    assert!(decode_scaled_reader(missing_term.as_slice(), 8).is_err());

    // 8. Header-only (ends with 0x00) -> rejected by both.
    let header_only = b"GIF89a\x02\x00\x02\x00\x00\x00\x00";
    assert!(!valid_gif(header_only));
    assert!(decode_scaled_reader(&header_only[..], 8).is_err());

    // 9. Profile::save enforces the aligned framing rules.
    let dir = sandbox();
    let mut p = Profile::open_in_place(&dir).unwrap();
    assert!(p
        .save(
            p.settings.clone(),
            Change::Import(PathBuf::from("bad-gce.gif"), trailing_gce),
            Change::Keep,
        )
        .is_err());
    assert!(p
        .save(
            p.settings.clone(),
            Change::Import(PathBuf::from("bad-comment.gif"), trailing_comment),
            Change::Keep,
        )
        .is_err());
    assert!(p
        .save(
            p.settings.clone(),
            Change::Import(PathBuf::from("no-trailer.gif"), without_trailer.clone()),
            Change::Keep,
        )
        .is_ok());
    assert_eq!(p.bytes(Role::Desktop), without_trailer);
}

#[test]
fn in_place_first_install_starts_clean_and_ignores_sibling_directories() {
    let dir = sandbox();
    let root = dir.parent().unwrap();
    let sibling = root.join("other-profile");
    let prod_dir = root.join("GifWalker");
    fs::create_dir_all(sibling.join("assets")).unwrap();
    fs::write(sibling.join("assets/desktop.gif"), gif(1)).unwrap();
    let sibling_json = serde_json::to_vec(&json!({
        "SizePx": 220,
        "DesktopManagedAsset": "assets/desktop.gif",
        "CursorEnabled": true
    }))
    .unwrap();
    fs::write(sibling.join(PRIMARY), &sibling_json).unwrap();

    let p1 = Profile::open_in_place(&prod_dir).unwrap();
    assert!(p1.first_run);
    assert_eq!(p1.settings, Settings::default());
    assert_eq!(p1.bytes(Role::Desktop), DEFAULT_GIF);
    assert_eq!(fs::read(sibling.join(PRIMARY)).unwrap(), sibling_json);

    let p2 = Profile::open_in_place(&prod_dir).unwrap();
    assert!(!p2.first_run);
    assert_eq!(p2.settings, Settings::default());
}

#[test]
fn in_place_loads_existing_migrates_legacy_and_revert_startup_keeps_bak() {
    let prod = sandbox();
    fs::create_dir_all(prod.join("assets")).unwrap();
    fs::write(prod.join("assets/desktop.gif"), gif(2)).unwrap();
    let legacy_cursor = prod.join("legacy-cursor.gif");
    fs::write(&legacy_cursor, gif(4)).unwrap();
    fs::write(
        prod.join(PRIMARY),
        json!({
            "SizePx": 108,
            "DesktopManagedAsset": "assets/desktop.gif",
            "CursorGifPath": legacy_cursor,
            "CustomFuture": "keep-me"
        })
        .to_string(),
    )
    .unwrap();

    let mut p = Profile::open_in_place(&prod).unwrap();
    assert!(!p.first_run);
    assert_eq!(p.settings.size_px, 108);
    assert_eq!(p.bytes(Role::Desktop), gif(2));
    assert_eq!(p.bytes(Role::Cursor), gif(4));
    assert!(!p.settings.cursor_managed_asset.is_empty());
    assert_eq!(p.settings.extra["CustomFuture"], "keep-me");

    let before_save = fs::read(prod.join(PRIMARY)).unwrap();
    let mut next = p.settings.clone();
    next.size_px = 132;
    next.start_with_windows = true;
    p.save(next, Change::Keep, Change::Keep).unwrap();
    assert_eq!(fs::read(prod.join(BACKUP)).unwrap(), before_save);

    p.revert_startup(false).unwrap();
    assert!(!p.settings.start_with_windows);
    assert_eq!(p.settings.size_px, 132);
    // `.bak` stays pointing at the pre-apply generation, not the failed startup state.
    assert_eq!(fs::read(prod.join(BACKUP)).unwrap(), before_save);
    let reopened = Profile::open_in_place(&prod).unwrap();
    assert!(!reopened.settings.start_with_windows);
    assert_eq!(reopened.settings.size_px, 132);
}
