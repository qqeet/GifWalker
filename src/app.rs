//! Core application controller, message loop, and preview capture entrypoint.
use crate::{
    bridge::{Action, Screen},
    media::{self, Media, Purpose, Slot, Source, ROLES},
    motion::{self, Area, Display, Follower, Walker, CURSOR_MAX_WIDTH_PX},
    native::{self, Event, HostWindow, Instance, TopmostDrift, TopmostOps, Win32TopmostOps},
    overlay::{cursor_pos, init_dpi_awareness, HighResTimer},
    profile::{Change, Profile, Role, Settings},
    render::{Playback, Pose, Sprite, TopmostCheckOutcome},
    ui::{
        tray::{Command as TrayCommand, Tray, TrayState},
        Ui,
    },
};
use std::{
    path::{Path, PathBuf},
    ptr::null_mut,
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
};

const DESKTOP_STEP_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 60);
const FULLSCREEN_POLL_INTERVAL: Duration = Duration::from_millis(250);
const DECODER_POLL_INTERVAL: Duration = Duration::from_millis(16);
const IDLE_SLEEP_MAX: Duration = Duration::from_millis(500);

const MSG_LOADING: &str = "正在載入 GIF…";
const MSG_APPLY_PENDING: &str = "GIF 仍在載入中，請稍候載入完成後再套用";
const MSG_APPLIED: &str = "已套用設定";
const MSG_STARTUP_FAILED: &str = "已套用其他設定，但無法更新開機自動啟動，開機啟動選項已還原。";
const MSG_STARTUP_ROLLBACK_FAILED: &str =
    "已套用其他設定，但無法更新開機自動啟動，且設定檔中的開機啟動選項未能還原。";
const MSG_PICK_STAGED: &str = "已載入預覽，請按「套用」或「儲存並關閉」生效";
const MSG_RESET_STAGED: &str = "已切換預覽為內建角色，請按「套用」或「儲存並關閉」生效";
const MSG_DROP_APPLIED: &str = "已匯入並套用 GIF 角色";
const MSG_DROP_INVALID: &str = "一次請拖入一個本機 GIF 檔案";
const MSG_RENDER_SUSPENDED: &str = "角色畫面更新持續失敗，已暫停該角色渲染以維持系統回應";

type StartupSyncFn = Box<dyn FnMut(bool) -> std::io::Result<()>>;

pub struct Controller {
    pub profile: Profile,
    pub displays: Vec<Display>,
    pub slots: [Slot; 2],
    pub draft: Option<Settings>,
    pub paused: bool,
    pub walker: Walker,
    pub desktop_sprite: Option<Sprite>,
    pub desktop_hidden_fs: bool,
    pub follower: Follower,
    pub cursor_sprite: Option<Sprite>,
    pub cursor_hidden_fs: bool,
    preview_clocks: [Option<Playback>; 2],
    last_fs_check: Instant,
    last_cursor: (i32, i32),
    opacity_zero: bool,
    pub last_status: Option<String>,
    pub last_notice: Option<(String, bool)>,
    force_desktop_redraw: bool,
    force_cursor_redraw: bool,
    draft_epoch: u64,
    pending_pick_epoch: [Option<u64>; 2],
    paused_walker_x: Option<f64>,
    startup_sync: Option<StartupSyncFn>,
}

impl Controller {
    pub fn new(
        profile: Profile,
        displays: Vec<Display>,
        cursor_init: (i32, i32),
        now: Instant,
        opacity_zero: bool,
    ) -> Result<Self, String> {
        Self::new_with_cache_budget(
            profile,
            displays,
            cursor_init,
            now,
            opacity_zero,
            crate::gif_decode::MAX_CACHE_BYTES,
        )
    }

    pub(crate) fn new_with_cache_budget(
        profile: Profile,
        displays: Vec<Display>,
        cursor_init: (i32, i32),
        now: Instant,
        opacity_zero: bool,
        cache_budget: usize,
    ) -> Result<Self, String> {
        if displays.is_empty() {
            return Err("無法取得目前螢幕".into());
        }
        let primary = motion::primary(&displays);
        let desktop_mon = motion::selected(&displays, &profile.settings);
        let desktop_h = motion::scaled_desktop_height_px(&profile.settings, desktop_mon, primary);
        let cursor_mon = motion::under(&displays, cursor_init);
        let cursor_h = motion::scaled_cursor_height_px(&profile.settings, cursor_mon, primary);
        let cursor_offset = motion::scaled_cursor_offset_px(&profile.settings, cursor_mon, primary);
        let desktop_slot =
            Slot::new_with_height_and_budget(&profile, Role::Desktop, desktop_h, cache_budget)?;
        let cursor_slot =
            Slot::new_with_height_and_budget(&profile, Role::Cursor, cursor_h, cache_budget)?;
        let follower =
            Follower::new_with_offset(cursor_init, cursor_offset, &profile.settings, now);
        let startup_sync: Option<StartupSyncFn> = if opacity_zero {
            None
        } else {
            Some(Box::new(crate::profile::startup::sync_startup))
        };
        let mut ctrl = Self {
            profile,
            displays,
            slots: [desktop_slot, cursor_slot],
            draft: None,
            paused: false,
            walker: Walker::default(),
            desktop_sprite: None,
            desktop_hidden_fs: false,
            follower,
            cursor_sprite: None,
            cursor_hidden_fs: false,
            preview_clocks: [None, None],
            last_fs_check: now.checked_sub(FULLSCREEN_POLL_INTERVAL).unwrap_or(now),
            last_cursor: cursor_init,
            opacity_zero,
            last_status: None,
            last_notice: None,
            force_desktop_redraw: true,
            force_cursor_redraw: true,
            draft_epoch: 0,
            pending_pick_epoch: [None, None],
            paused_walker_x: None,
            startup_sync,
        };
        ctrl.sync_overlays(now);
        Ok(ctrl)
    }

    pub fn set_startup_sync(&mut self, hook: impl FnMut(bool) -> std::io::Result<()> + 'static) {
        self.startup_sync = Some(Box::new(hook));
    }

    pub fn screens(&self) -> Vec<Screen> {
        self.displays.iter().map(|d| d.info.clone()).collect()
    }

    fn primary_display(&self) -> &Display {
        motion::primary(&self.displays)
    }

    fn desktop_target_height(&self, settings: &Settings) -> u32 {
        let target = motion::selected(&self.displays, settings);
        motion::scaled_desktop_height_px(settings, target, self.primary_display())
    }

    fn cursor_target_height(&self, settings: &Settings, cursor_pt: (i32, i32)) -> u32 {
        let target = motion::under(&self.displays, cursor_pt);
        motion::scaled_cursor_height_px(settings, target, self.primary_display())
    }

    fn target_height(&self, settings: &Settings, role: Role) -> u32 {
        match role {
            Role::Desktop => self.desktop_target_height(settings),
            Role::Cursor => self.cursor_target_height(settings, self.last_cursor),
        }
    }

    fn committed_target_height(&self, role: Role) -> u32 {
        self.target_height(&self.profile.settings, role)
    }

    fn committed_reference_height(&self, role: Role) -> u32 {
        media::height(&self.profile.settings, role).max(1)
    }

    fn ensure_committed_slot(&mut self, role: Role) {
        let idx = media::index(role);
        let desired_h = self.committed_target_height(role);
        let ref_h = self.committed_reference_height(role);
        self.slots[idx].ensure_committed_with_reference(desired_h, ref_h);
    }

    fn desktop_layout(&self, settings: &Settings, aspect: f64) -> motion::Layout {
        let target = motion::selected(&self.displays, settings);
        motion::desktop_for_display(target, self.primary_display(), settings, aspect)
    }

    fn overlay_display(&self, sprite: &Sprite) -> Option<&Display> {
        let pose = sprite.pose()?;
        let rect = Area {
            left: pose.pos.0,
            top: pose.pos.1,
            right: pose.pos.0.saturating_add(pose.size.0.max(1) as i32),
            bottom: pose.pos.1.saturating_add(pose.visible.max(1) as i32),
        };
        let best = motion::under_rect(&self.displays, rect);
        let best_overlap = rect.intersection_area(best.area);
        if best_overlap > 0 {
            if let Some(hwnd) = sprite.hwnd() {
                if let Some((dev_id, mon_area)) = unsafe { native::monitor_for_hwnd(hwnd) } {
                    if let Some(matched) = self
                        .displays
                        .iter()
                        .find(|d| d.info.id.eq_ignore_ascii_case(&dev_id) && d.area == mon_area)
                    {
                        if rect.intersection_area(matched.area) == best_overlap {
                            return Some(matched);
                        }
                    }
                }
            }
        }
        Some(best)
    }

    pub fn overlay_dpi_stale(&self, hwnd: usize, dpi_x: u32, dpi_y: u32) -> bool {
        if dpi_x == 0 || dpi_y == 0 {
            return false;
        }
        let sprite = if self
            .desktop_sprite
            .as_ref()
            .and_then(Sprite::hwnd)
            .is_some_and(|h| h as usize == hwnd)
        {
            self.desktop_sprite.as_ref()
        } else if self
            .cursor_sprite
            .as_ref()
            .and_then(Sprite::hwnd)
            .is_some_and(|h| h as usize == hwnd)
        {
            self.cursor_sprite.as_ref()
        } else {
            None
        };
        sprite
            .and_then(|s| self.overlay_display(s))
            .is_some_and(|d| {
                d.effective_dpi_x() != motion::normalize_dpi(dpi_x)
                    || d.effective_dpi_y() != motion::normalize_dpi(dpi_y)
            })
    }

    pub fn effective_desktop_settings(&self) -> &Settings {
        self.draft.as_ref().unwrap_or(&self.profile.settings)
    }

    pub fn effective_desktop_media(&self) -> &Arc<Media> {
        if self.draft.is_some() {
            self.slots[0].visible()
        } else {
            &self.slots[0].saved
        }
    }

    pub fn effective_cursor_settings(&self) -> &Settings {
        self.draft.as_ref().unwrap_or(&self.profile.settings)
    }

    pub fn effective_cursor_media(&self) -> &Arc<Media> {
        if self.draft.is_some() {
            self.slots[1].visible()
        } else {
            &self.slots[1].saved
        }
    }

    fn new_sprite(&self, media: &Arc<Media>, now: Instant) -> Sprite {
        if self.opacity_zero {
            Sprite::new_hidden(media, now)
        } else {
            Sprite::new(media, now)
        }
    }

    pub fn sync_overlays(&mut self, now: Instant) {
        let desktop_cfg = self.effective_desktop_settings().clone();
        if desktop_cfg.desktop_enabled {
            if self.desktop_sprite.is_none() {
                let media = self.effective_desktop_media().clone();
                let sprite = self.new_sprite(&media, now);
                self.desktop_sprite = Some(sprite);
            }
            self.force_desktop_redraw = true;
        } else {
            self.desktop_sprite = None;
            self.desktop_hidden_fs = false;
        }

        let cursor_cfg = self.effective_cursor_settings().clone();
        if cursor_cfg.cursor_enabled {
            if self.cursor_sprite.is_none() {
                let media = self.effective_cursor_media().clone();
                let sprite = self.new_sprite(&media, now);
                let cursor_mon = motion::under(&self.displays, self.last_cursor);
                let offset = motion::scaled_cursor_offset_px(
                    &cursor_cfg,
                    cursor_mon,
                    self.primary_display(),
                );
                self.follower
                    .reset_with_offset(self.last_cursor, offset, &cursor_cfg, now);
                self.cursor_sprite = Some(sprite);
            }
            self.force_cursor_redraw = true;
        } else {
            self.cursor_sprite = None;
            self.cursor_hidden_fs = false;
        }
    }

    fn emit_status(&mut self, ui: &mut Ui, message: &str) {
        self.last_status = Some(message.to_owned());
        ui.status(message);
    }

    fn emit_notice(&mut self, ui: &mut Ui, tray: &Option<Tray>, message: &str, is_error: bool) {
        self.last_notice = Some((message.to_owned(), is_error));
        if ui.is_open() {
            self.emit_status(ui, message);
        } else if let Some(t) = tray {
            t.notify(message, is_error);
        }
    }

    fn clear_previews(&mut self) {
        self.preview_clocks = [None, None];
    }

    fn push_preview(&mut self, role: Role, ui: &mut Ui, now: Instant, reset_clock: bool) {
        let idx = media::index(role);
        let media = self.slots[idx].visible().clone();
        let clock = match (reset_clock, self.preview_clocks[idx].as_mut()) {
            (false, Some(clock)) => {
                let _ = clock.step(&media, now);
                clock
            }
            _ => self.preview_clocks[idx].insert(Playback::new(&media, now)),
        };
        let (w, h) = clock.dimensions();
        ui.preview(role, w, h, clock.frame());
    }

    pub fn open_settings(&mut self, ui: &mut Ui, now: Instant) {
        let screens = self.screens();
        if ui.is_open() {
            // Focus/restore existing window without overwriting unsaved draft.
            ui.open(&self.profile.settings, &screens);
            return;
        }
        if self.draft.is_none() {
            self.draft_epoch = self.draft_epoch.wrapping_add(1);
            self.pending_pick_epoch = [None, None];
            self.paused_walker_x = if self.paused && self.walker.is_initialized() {
                Some(self.walker.x())
            } else {
                None
            };
            for role in ROLES {
                let idx = media::index(role);
                self.slots[idx].revert();
                self.ensure_committed_slot(role);
            }
        }
        self.draft = Some(self.profile.settings.clone());
        self.push_preview(Role::Desktop, ui, now, true);
        self.push_preview(Role::Cursor, ui, now, true);
        ui.open(&self.profile.settings, &screens);
        if !ui.is_open() {
            self.clear_previews();
        }
    }

    fn try_save_committed(&mut self, next: Settings, ui: &mut Ui, tray: &mut Option<Tray>) -> bool {
        match self.profile.save(next, Change::Keep, Change::Keep) {
            Ok(()) => true,
            Err(err) => {
                self.sync_tray_state(tray);
                self.emit_notice(ui, tray, &err, true);
                false
            }
        }
    }

    fn sync_tray_state(&self, tray: &mut Option<Tray>) {
        if let Some(t) = tray.as_mut() {
            t.update(TrayState::from_settings(
                &self.profile.settings,
                self.paused,
            ));
        }
    }

    /// Processes a tray menu command. Returns `true` when the application should exit.
    pub fn handle_tray_command(
        &mut self,
        cmd: TrayCommand,
        ui: &mut Ui,
        tray: &mut Option<Tray>,
        now: Instant,
    ) -> bool {
        match cmd {
            TrayCommand::OpenSettings => {
                self.open_settings(ui, now);
            }
            TrayCommand::ToggleDesktopEnabled(enabled) => {
                let mut next = self.profile.settings.clone();
                next.desktop_enabled = enabled;
                if self.try_save_committed(next, ui, tray) {
                    if let Some(d) = self.draft.as_mut() {
                        d.desktop_enabled = enabled;
                    }
                    if ui.is_open() {
                        ui.sync_external_toggles(Some(enabled), None, None, None);
                    }
                    self.sync_overlays(now);
                    self.sync_tray_state(tray);
                }
            }
            TrayCommand::ToggleCursorEnabled(enabled) => {
                let mut next = self.profile.settings.clone();
                next.cursor_enabled = enabled;
                if self.try_save_committed(next, ui, tray) {
                    if let Some(d) = self.draft.as_mut() {
                        d.cursor_enabled = enabled;
                    }
                    if ui.is_open() {
                        ui.sync_external_toggles(None, Some(enabled), None, None);
                    }
                    self.sync_overlays(now);
                    self.sync_tray_state(tray);
                }
            }
            TrayCommand::TogglePause(paused) => {
                if self.profile.settings.desktop_enabled {
                    self.paused = paused;
                    if paused {
                        if self.draft.is_some()
                            && self.paused_walker_x.is_none()
                            && self.walker.is_initialized()
                        {
                            self.paused_walker_x = Some(self.walker.x());
                        }
                    } else {
                        self.paused_walker_x = None;
                    }
                    if let Some(t) = tray.as_mut() {
                        t.update_paused(paused);
                    }
                    self.force_desktop_redraw = true;
                }
            }
            TrayCommand::ToggleClickThrough(enabled) => {
                let mut next = self.profile.settings.clone();
                next.click_through = enabled;
                if self.try_save_committed(next, ui, tray) {
                    if let Some(d) = self.draft.as_mut() {
                        d.click_through = enabled;
                    }
                    if ui.is_open() {
                        ui.sync_external_toggles(None, None, Some(enabled), None);
                    }
                    self.force_desktop_redraw = true;
                    self.sync_tray_state(tray);
                }
            }
            TrayCommand::ToggleTopmost(enabled) => {
                let mut next = self.profile.settings.clone();
                next.topmost = enabled;
                if self.try_save_committed(next, ui, tray) {
                    if let Some(d) = self.draft.as_mut() {
                        d.topmost = enabled;
                    }
                    if ui.is_open() {
                        ui.sync_external_toggles(None, None, None, Some(enabled));
                    }
                    self.force_desktop_redraw = true;
                    self.sync_tray_state(tray);
                }
            }
            TrayCommand::Quit => return true,
        }
        false
    }

    pub fn handle_ui_action(
        &mut self,
        action: Action,
        ui: &mut Ui,
        tray: &mut Option<Tray>,
        now: Instant,
    ) {
        match action {
            Action::Draft(mut next) => {
                next.normalize();
                if self.draft.is_none() && self.paused && self.walker.is_initialized() {
                    self.paused_walker_x = Some(self.walker.x());
                }
                self.draft = Some(next);
                self.sync_overlays(now);
                if !self.effective_cursor_settings().cursor_hide_on_fullscreen {
                    self.cursor_hidden_fs = false;
                }
                self.last_fs_check = now.checked_sub(FULLSCREEN_POLL_INTERVAL).unwrap_or(now);
                self.force_desktop_redraw = true;
                self.force_cursor_redraw = true;
            }
            Action::Select(role, path, immediate_drop) => {
                let idx = media::index(role);
                let (target_h, ref_h) = if immediate_drop {
                    (
                        self.committed_target_height(role),
                        self.committed_reference_height(role),
                    )
                } else {
                    let active_settings = self.draft.as_ref().unwrap_or(&self.profile.settings);
                    (
                        self.target_height(active_settings, role),
                        media::height(active_settings, role).max(1),
                    )
                };
                let purpose = if immediate_drop {
                    self.pending_pick_epoch[idx] = None;
                    Purpose::Drop
                } else {
                    self.pending_pick_epoch[idx] = Some(self.draft_epoch);
                    Purpose::Pick
                };
                self.slots[idx].decoder.submit_with_reference(
                    Source::File(path),
                    target_h,
                    Some(ref_h),
                    purpose,
                );
                self.emit_status(ui, MSG_LOADING);
            }
            Action::Reset(role) => {
                let idx = media::index(role);
                self.pending_pick_epoch[idx] = None;
                if matches!(self.slots[idx].decoder.waiting, Some(Purpose::Pick)) {
                    self.slots[idx].decoder.cancel();
                }
                self.ensure_committed_slot(role);
                let active_settings = self.draft.as_ref().unwrap_or(&self.profile.settings);
                let target_h = self.target_height(active_settings, role);
                let ref_h = media::height(active_settings, role).max(1);
                let budget = self.slots[idx].cache_budget();
                if let Ok(builtin) = Media::decode_with_budget(
                    &Source::Builtin,
                    role,
                    target_h,
                    Some(ref_h),
                    budget,
                    || false,
                ) {
                    self.slots[idx].staged = Some(Arc::new(builtin));
                    self.slots[idx].change = Change::Default;
                    if let Some(d) = self.draft.as_mut() {
                        d.set_role_paths(role, String::new(), String::new());
                    }
                    ui.sync_role_asset(role, "", "");
                    if ui.is_open() {
                        self.push_preview(role, ui, now, true);
                    } else {
                        self.preview_clocks[idx] = None;
                    }
                    match role {
                        Role::Desktop => self.force_desktop_redraw = true,
                        Role::Cursor => self.force_cursor_redraw = true,
                    }
                    self.emit_status(ui, MSG_RESET_STAGED);
                }
            }
            Action::Apply(mut next, close_after) => {
                next.normalize();
                if self.slots.iter().any(|s| s.has_pending_import()) {
                    if self.draft.is_some() {
                        self.draft = Some(next);
                    }
                    self.emit_status(ui, MSG_APPLY_PENDING);
                    return;
                }
                let prev_startup = self.profile.settings.start_with_windows;
                let desktop_change = self.slots[0].change.clone();
                let cursor_change = self.slots[1].change.clone();
                match self
                    .profile
                    .save(next, desktop_change.clone(), cursor_change.clone())
                {
                    Ok(()) => {
                        for (role, chg) in [
                            (Role::Desktop, desktop_change),
                            (Role::Cursor, cursor_change),
                        ] {
                            let idx = media::index(role);
                            let desired_h = self.committed_target_height(role);
                            let ref_h = self.committed_reference_height(role);
                            let budget = self.slots[idx].cache_budget();
                            match chg {
                                Change::Keep => {}
                                Change::Default => {
                                    let builtin = match self.slots[idx].staged.take() {
                                        Some(staged) if staged.requested == desired_h => staged,
                                        fallback => Media::decode_with_budget(
                                            &Source::Builtin,
                                            role,
                                            desired_h,
                                            Some(ref_h),
                                            budget,
                                            || false,
                                        )
                                        .map(Arc::new)
                                        .unwrap_or_else(|_| {
                                            fallback
                                                .unwrap_or_else(|| self.slots[idx].saved.clone())
                                        }),
                                    };
                                    self.slots[idx].commit_media(builtin);
                                }
                                Change::Import(_, bytes) => {
                                    let staged = self.slots[idx].staged.take();
                                    match staged {
                                        Some(media) if *media.bytes == bytes => {
                                            self.slots[idx].commit_media(media);
                                        }
                                        _ => {
                                            self.slots[idx].commit_bytes(Arc::new(bytes), None);
                                        }
                                    }
                                }
                            }
                            self.slots[idx].ensure_committed_with_reference(desired_h, ref_h);
                        }

                        if let Some(s) = self.desktop_sprite.as_mut() {
                            s.resume_from_failure(now);
                        }
                        if let Some(s) = self.cursor_sprite.as_mut() {
                            s.resume_from_failure(now);
                        }

                        // Clamp desktop walker to new bounds without resetting X or bouncing.
                        let layout = self
                            .desktop_layout(&self.profile.settings, self.slots[0].saved.aspect());
                        self.walker.clamp_to(layout);

                        if !self.profile.settings.cursor_hide_on_fullscreen {
                            self.cursor_hidden_fs = false;
                        }

                        let startup_changed =
                            prev_startup != self.profile.settings.start_with_windows;
                        let mut startup_err_msg = None;
                        if startup_changed {
                            if let Some(sync_fn) = self.startup_sync.as_mut() {
                                if sync_fn(self.profile.settings.start_with_windows).is_err() {
                                    startup_err_msg = Some(
                                        if self.profile.revert_startup(prev_startup).is_ok() {
                                            MSG_STARTUP_FAILED
                                        } else {
                                            MSG_STARTUP_ROLLBACK_FAILED
                                        },
                                    );
                                }
                            }
                        }
                        if let Some(msg) = startup_err_msg {
                            if ui.is_open() {
                                self.draft = Some(self.profile.settings.clone());
                                ui.sync(&self.profile.settings);
                                self.push_preview(Role::Desktop, ui, now, false);
                                self.push_preview(Role::Cursor, ui, now, false);
                            } else if close_after {
                                self.draft_epoch = self.draft_epoch.wrapping_add(1);
                                self.pending_pick_epoch = [None, None];
                                self.draft = None;
                                self.clear_previews();
                            } else {
                                self.draft = Some(self.profile.settings.clone());
                                self.clear_previews();
                            }
                            self.emit_status(ui, msg);
                            self.last_notice = Some((msg.to_owned(), true));
                            if !ui.is_open() {
                                if let Some(t) = tray.as_ref() {
                                    t.notify(msg, true);
                                }
                            }
                        } else if close_after {
                            self.draft_epoch = self.draft_epoch.wrapping_add(1);
                            self.pending_pick_epoch = [None, None];
                            self.draft = None;
                            self.clear_previews();
                            ui.close();
                        } else {
                            self.draft = Some(self.profile.settings.clone());
                            ui.sync(&self.profile.settings);
                            if ui.is_open() {
                                self.push_preview(Role::Desktop, ui, now, false);
                                self.push_preview(Role::Cursor, ui, now, false);
                            } else {
                                self.clear_previews();
                            }
                            self.emit_status(ui, MSG_APPLIED);
                        }
                        self.paused_walker_x = if self.draft.is_some()
                            && self.paused
                            && self.walker.is_initialized()
                        {
                            Some(self.walker.x())
                        } else {
                            None
                        };
                        self.last_fs_check =
                            now.checked_sub(FULLSCREEN_POLL_INTERVAL).unwrap_or(now);
                        self.sync_overlays(now);
                        self.sync_tray_state(tray);
                    }
                    Err(err) => {
                        self.emit_status(ui, &err);
                    }
                }
            }
            Action::Cancel => {
                self.draft_epoch = self.draft_epoch.wrapping_add(1);
                self.pending_pick_epoch = [None, None];
                for role in ROLES {
                    let idx = media::index(role);
                    self.slots[idx].revert();
                    self.ensure_committed_slot(role);
                }
                self.draft = None;
                self.clear_previews();
                ui.close();
                let layout =
                    self.desktop_layout(&self.profile.settings, self.slots[0].saved.aspect());
                if self.paused {
                    if let Some(saved_x) = self.paused_walker_x.take() {
                        self.walker.set_x(saved_x, layout);
                    } else {
                        self.walker.clamp_to(layout);
                    }
                } else {
                    self.paused_walker_x = None;
                    self.walker.clamp_to(layout);
                }
                if !self.profile.settings.cursor_hide_on_fullscreen {
                    self.cursor_hidden_fs = false;
                }
                self.last_fs_check = now.checked_sub(FULLSCREEN_POLL_INTERVAL).unwrap_or(now);
                self.sync_overlays(now);
                self.sync_tray_state(tray);
            }
        }
    }

    pub fn handle_desktop_drop(
        &mut self,
        opt_path: Option<PathBuf>,
        ui: &mut Ui,
        tray: &Option<Tray>,
    ) {
        let desktop_cfg = self.effective_desktop_settings();
        if !desktop_cfg.desktop_enabled || desktop_cfg.click_through {
            return;
        }
        match opt_path {
            Some(path) if media::path_ok(&path) && path.is_file() => {
                let h = self.committed_target_height(Role::Desktop);
                let ref_h = self.committed_reference_height(Role::Desktop);
                self.pending_pick_epoch[0] = None;
                self.slots[0].decoder.submit_with_reference(
                    Source::File(path),
                    h,
                    Some(ref_h),
                    Purpose::Drop,
                );
            }
            _ => {
                self.emit_notice(ui, tray, MSG_DROP_INVALID, true);
            }
        }
    }

    pub fn poll_decoders(&mut self, ui: &mut Ui, tray: &Option<Tray>, now: Instant) -> bool {
        let mut updated = false;
        for role in ROLES {
            let idx = media::index(role);
            let Some(loaded) = self.slots[idx].decoder.poll() else {
                continue;
            };
            updated = true;
            let committed_h = self.committed_target_height(role);
            let committed_ref_h = self.committed_reference_height(role);
            match loaded.purpose {
                Purpose::Initial | Purpose::Resize => match loaded.media {
                    Ok(media) => {
                        if self.slots[idx].accept_committed_media(media, committed_h) {
                            if ui.is_open() {
                                if self.slots[idx].staged.is_none() {
                                    self.push_preview(
                                        role,
                                        ui,
                                        now,
                                        loaded.purpose == Purpose::Initial,
                                    );
                                }
                            } else {
                                self.preview_clocks[idx] = None;
                            }
                            if role == Role::Desktop {
                                let desktop_cfg = self.effective_desktop_settings().clone();
                                let layout = self.desktop_layout(
                                    &desktop_cfg,
                                    self.effective_desktop_media().aspect(),
                                );
                                self.walker.clamp_to(layout);
                                self.force_desktop_redraw = true;
                            } else {
                                self.force_cursor_redraw = true;
                            }
                        }
                        self.slots[idx]
                            .ensure_committed_with_reference(committed_h, committed_ref_h);
                    }
                    Err(_) => {
                        if let Source::Captured(bytes) = loaded.source {
                            self.slots[idx].mark_committed_decode_failed(&bytes, loaded.requested);
                        }
                        self.slots[idx]
                            .ensure_committed_with_reference(committed_h, committed_ref_h);
                    }
                },
                Purpose::Pick => {
                    let epoch_ok = self.pending_pick_epoch[idx].take() == Some(self.draft_epoch);
                    if !epoch_ok {
                        self.slots[idx]
                            .ensure_committed_with_reference(committed_h, committed_ref_h);
                        continue;
                    }
                    match loaded.media {
                        Ok(media) => {
                            let path = match loaded.source {
                                Source::File(p) => p,
                                _ => PathBuf::new(),
                            };
                            self.slots[idx].change =
                                Change::Import(path.clone(), (*media.bytes).clone());
                            self.slots[idx].staged = Some(media);
                            let path_str = path.to_string_lossy().into_owned();
                            if let Some(d) = self.draft.as_mut() {
                                d.set_role_paths(role, path_str.clone(), String::new());
                            }
                            if ui.is_open() {
                                ui.sync_role_asset(role, &path_str, "");
                                self.push_preview(role, ui, now, true);
                                self.emit_status(ui, MSG_PICK_STAGED);
                            }
                            match role {
                                Role::Desktop => self.force_desktop_redraw = true,
                                Role::Cursor => self.force_cursor_redraw = true,
                            }
                            self.slots[idx]
                                .ensure_committed_with_reference(committed_h, committed_ref_h);
                        }
                        Err(err) => {
                            self.emit_notice(ui, tray, err, true);
                            self.slots[idx]
                                .ensure_committed_with_reference(committed_h, committed_ref_h);
                        }
                    }
                }
                Purpose::Drop => match loaded.media {
                    Ok(media) => {
                        let path = match loaded.source {
                            Source::File(p) => p,
                            _ => PathBuf::new(),
                        };
                        let committed = self.profile.settings.clone();
                        let import = Change::Import(path, (*media.bytes).clone());
                        let (d_chg, c_chg) = match role {
                            Role::Desktop => (import, Change::Keep),
                            Role::Cursor => (Change::Keep, import),
                        };
                        match self.profile.save(committed, d_chg, c_chg) {
                            Ok(()) => {
                                self.slots[idx].commit_media(media);
                                self.ensure_committed_slot(role);
                                let (orig, managed) = self.profile.settings.role_paths(role);
                                let orig = orig.to_owned();
                                let managed = managed.to_owned();
                                if let Some(d) = self.draft.as_mut() {
                                    d.set_role_paths(role, orig.clone(), managed.clone());
                                }
                                if ui.is_open() {
                                    ui.sync_role_asset(role, &orig, &managed);
                                    self.push_preview(role, ui, now, true);
                                } else {
                                    self.preview_clocks[idx] = None;
                                }
                                self.emit_notice(ui, tray, MSG_DROP_APPLIED, false);
                                if role == Role::Desktop {
                                    let desktop_cfg = self.effective_desktop_settings().clone();
                                    let layout = self.desktop_layout(
                                        &desktop_cfg,
                                        self.effective_desktop_media().aspect(),
                                    );
                                    self.walker.clamp_to(layout);
                                    self.force_desktop_redraw = true;
                                } else {
                                    self.force_cursor_redraw = true;
                                }
                            }
                            Err(err) => {
                                self.emit_notice(ui, tray, &err, true);
                                self.slots[idx]
                                    .ensure_committed_with_reference(committed_h, committed_ref_h);
                            }
                        }
                    }
                    Err(err) => {
                        self.emit_notice(ui, tray, err, true);
                        self.slots[idx]
                            .ensure_committed_with_reference(committed_h, committed_ref_h);
                    }
                },
            }
        }
        updated
    }

    pub fn refresh_displays(&mut self, next_displays: Vec<Display>, ui: &mut Ui) {
        if next_displays.is_empty() {
            return;
        }
        self.displays = next_displays;
        let screens = self.screens();
        ui.screens(&screens);
        let desktop_cfg = self.effective_desktop_settings().clone();
        let layout = self.desktop_layout(&desktop_cfg, self.effective_desktop_media().aspect());
        self.walker.clamp_to(layout);
        for role in ROLES {
            self.ensure_committed_slot(role);
        }
        let now = Instant::now();
        if let Some(s) = self.desktop_sprite.as_mut() {
            s.resume_from_failure(now);
            s.request_zorder_check(now);
        }
        if let Some(s) = self.cursor_sprite.as_mut() {
            s.resume_from_failure(now);
            s.request_zorder_check(now);
        }
        self.force_desktop_redraw = true;
        self.force_cursor_redraw = true;
    }

    pub fn maintain_zorder(&mut self, now: Instant) {
        let mut ops = Win32TopmostOps;
        let _ = self.maintain_zorder_with(now, &mut ops);
    }

    pub fn maintain_zorder_with<O: TopmostOps>(
        &mut self,
        now: Instant,
        ops: &mut O,
    ) -> (TopmostCheckOutcome, TopmostCheckOutcome) {
        let desktop_top = self.effective_desktop_settings().desktop_enabled
            && !self.desktop_hidden_fs
            && self.effective_desktop_settings().topmost;
        let desktop_outcome = match self.desktop_sprite.as_mut() {
            Some(sprite) => sprite.maintain_zorder_with(now, desktop_top, ops),
            None => TopmostCheckOutcome::Skipped,
        };
        if matches!(
            desktop_outcome,
            TopmostCheckOutcome::Restored(TopmostDrift::Minimized | TopmostDrift::ExternallyHidden)
        ) {
            self.force_desktop_redraw = true;
        }

        let cursor_top = self.effective_cursor_settings().cursor_enabled && !self.cursor_hidden_fs;
        let cursor_outcome = match self.cursor_sprite.as_mut() {
            Some(sprite) => sprite.maintain_zorder_with(now, cursor_top, ops),
            None => TopmostCheckOutcome::Skipped,
        };
        if matches!(
            cursor_outcome,
            TopmostCheckOutcome::Restored(TopmostDrift::Minimized | TopmostDrift::ExternallyHidden)
        ) {
            self.force_cursor_redraw = true;
        }

        (desktop_outcome, cursor_outcome)
    }

    pub fn check_fullscreen(&mut self, fg: Option<Area>) {
        // Desktop overlay hides when target monitor has fullscreen foreground window.
        let desktop_cfg = self.effective_desktop_settings();
        if desktop_cfg.desktop_enabled {
            let d = motion::selected(&self.displays, desktop_cfg);
            let fs = fg.is_some_and(|r| d.area.covered_by(r));
            if fs && !self.desktop_hidden_fs {
                self.desktop_hidden_fs = true;
                if let Some(s) = self.desktop_sprite.as_mut() {
                    s.hide();
                }
            } else if !fs && self.desktop_hidden_fs {
                self.desktop_hidden_fs = false;
                self.force_desktop_redraw = true;
            }
        } else {
            self.desktop_hidden_fs = false;
        }

        // Cursor overlay hides when cursor's monitor has fullscreen window (if option enabled).
        let cursor_cfg = self.effective_cursor_settings();
        if cursor_cfg.cursor_enabled && cursor_cfg.cursor_hide_on_fullscreen {
            let mon = motion::under(&self.displays, self.last_cursor);
            let fs = fg.is_some_and(|r| mon.area.covered_by(r));
            if fs && !self.cursor_hidden_fs {
                self.cursor_hidden_fs = true;
                if let Some(s) = self.cursor_sprite.as_mut() {
                    s.hide();
                }
            } else if !fs && self.cursor_hidden_fs {
                self.cursor_hidden_fs = false;
                self.force_cursor_redraw = true;
            }
        } else if self.cursor_hidden_fs {
            self.cursor_hidden_fs = false;
            self.force_cursor_redraw = true;
        }
    }

    pub fn tick(&mut self, now: Instant, cursor_pt: (i32, i32), ui: &mut Ui) -> Result<(), String> {
        self.last_cursor = cursor_pt;
        let mut first_err: Option<String> = None;

        // 1. Desktop overlay step & draw (uses live draft when settings dialog is open)
        let desktop_cfg = self.effective_desktop_settings().clone();
        if desktop_cfg.desktop_enabled && !self.desktop_hidden_fs {
            if self
                .desktop_sprite
                .as_ref()
                .is_some_and(|s| s.is_suspended())
            {
                self.force_desktop_redraw = false;
            } else {
                let should_step = self.force_desktop_redraw
                    || self.desktop_sprite.as_ref().is_some_and(|s| now >= s.next);
                if should_step {
                    self.force_desktop_redraw = false;
                    let media = self.effective_desktop_media().clone();
                    let layout = self.desktop_layout(&desktop_cfg, media.aspect());
                    if let Some(sprite) = self.desktop_sprite.as_mut() {
                        let dt = sprite.delta(now);
                        let (x, flip) = self.walker.step(layout, &desktop_cfg, dt, self.paused);
                        let pose = Pose {
                            pos: (x, layout.y),
                            size: (layout.width, layout.height),
                            visible: layout.visible,
                            flip,
                            pass: desktop_cfg.click_through,
                            top: desktop_cfg.topmost,
                        };
                        let interval = if self.paused {
                            // When paused, only animation frame due time needs to wake desktop.
                            Duration::from_millis(100)
                        } else {
                            DESKTOP_STEP_PERIOD
                        };
                        if let Err(err) = sprite.draw(now, &media, pose, interval) {
                            first_err.get_or_insert(err);
                        }
                    }
                }
            }
        }

        // 2. Cursor overlay step & draw (uses live draft when settings dialog is open)
        let cursor_cfg = self.effective_cursor_settings().clone();
        if cursor_cfg.cursor_enabled && !self.cursor_hidden_fs {
            if self
                .cursor_sprite
                .as_ref()
                .is_some_and(|s| s.is_suspended())
            {
                self.force_cursor_redraw = false;
            } else {
                let should_step = self.force_cursor_redraw
                    || self.cursor_sprite.as_ref().is_some_and(|s| now >= s.next);
                if should_step {
                    self.force_cursor_redraw = false;
                    let (mon_hz, cursor_h, cursor_offset, committed_cursor_h) = {
                        let mon = motion::under(&self.displays, cursor_pt);
                        let primary = self.primary_display();
                        (
                            mon.hz,
                            motion::scaled_cursor_height_px(&cursor_cfg, mon, primary),
                            motion::scaled_cursor_offset_px(&cursor_cfg, mon, primary),
                            motion::scaled_cursor_height_px(&self.profile.settings, mon, primary),
                        )
                    };
                    let cursor_ref_h = self.committed_reference_height(Role::Cursor);
                    self.slots[1].ensure_committed_with_reference(committed_cursor_h, cursor_ref_h);
                    let media = self.effective_cursor_media().clone();
                    let (w, h) = motion::fit(media.aspect(), cursor_h, CURSOR_MAX_WIDTH_PX);
                    if let Some(sprite) = self.cursor_sprite.as_mut() {
                        let dt = sprite.delta(now);
                        let next_gif_due = sprite.next_gif_due();
                        let (pos, flip, interval) = self.follower.step_with_offset_and_gif_due(
                            cursor_pt,
                            cursor_offset,
                            &cursor_cfg,
                            dt,
                            now,
                            mon_hz,
                            next_gif_due,
                        );
                        let pose = Pose {
                            pos,
                            size: (w, h),
                            visible: h,
                            flip,
                            pass: true, // Cursor sprite is always click-through
                            top: true,  // Cursor sprite is always topmost
                        };
                        if let Err(err) = sprite.draw(now, &media, pose, interval) {
                            first_err.get_or_insert(err);
                        }
                    }
                }
            }
        }

        // 3. Settings dialog animated previews (always unmirrored)
        if ui.is_open() {
            for role in ROLES {
                let idx = media::index(role);
                let media = self.slots[idx].visible().clone();
                match self.preview_clocks[idx].as_mut() {
                    Some(clock) => {
                        if clock.step(&media, now) {
                            let (w, h) = clock.dimensions();
                            ui.preview(role, w, h, clock.frame());
                        }
                    }
                    None => {
                        self.push_preview(role, ui, now, true);
                    }
                }
            }
        } else if self.preview_clocks.iter().any(Option::is_some) {
            self.clear_previews();
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    pub fn next_wakeup(&self, now: Instant, ui: &Ui) -> Duration {
        let mut wake: Option<Instant> = None;
        let mut consider = |t: Instant| {
            wake = Some(match wake {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        if self.effective_desktop_settings().desktop_enabled && !self.desktop_hidden_fs {
            if let Some(s) = &self.desktop_sprite {
                if !s.is_suspended() {
                    if self.force_desktop_redraw {
                        return Duration::ZERO;
                    }
                    consider(s.next);
                }
            }
        }

        if self.effective_cursor_settings().cursor_enabled && !self.cursor_hidden_fs {
            if let Some(s) = &self.cursor_sprite {
                if !s.is_suspended() {
                    if self.force_cursor_redraw {
                        return Duration::ZERO;
                    }
                    consider(s.next);
                }
            }
        }

        if ui.is_open() {
            for clock in self.preview_clocks.iter().flatten() {
                if let Some(due) = clock.due() {
                    consider(due);
                }
            }
        }

        if self.slots.iter().any(|s| s.decoder.is_waiting()) {
            consider(now + DECODER_POLL_INTERVAL);
        }

        if self.effective_desktop_settings().desktop_enabled
            || self.effective_cursor_settings().cursor_enabled
        {
            consider(self.last_fs_check + FULLSCREEN_POLL_INTERVAL);
        }

        match wake {
            Some(t) if t <= now => Duration::ZERO,
            Some(t) => (t - now).min(IDLE_SLEEP_MAX),
            None => IDLE_SLEEP_MAX,
        }
    }
}

fn pump_ui_messages(ui: &Ui) -> bool {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    let mut quit = false;
    unsafe {
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            if msg.message == WM_QUIT {
                quit = true;
                break;
            }
            if !ui.preprocess(&msg) {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    quit
}

/// Launches the Windows x64 GifWalker application.
pub fn run(open_settings_immediately: bool) -> i32 {
    init_dpi_awareness();

    let instance = match Instance::acquire(false) {
        Ok(Some(inst)) => inst,
        Ok(None) => return 0, // Existing instance signaled to open settings.
        Err(_) => return 1,
    };

    let profile = {
        let dir = match Profile::default_dir() {
            Ok(d) => d,
            Err(_) => return 1,
        };
        match Profile::open_in_place(&dir) {
            Ok(p) => p,
            Err(_) => return 1,
        }
    };
    let displays = match native::displays() {
        Ok(d) => d,
        Err(_) => return 1,
    };
    let _host = match HostWindow::create() {
        Ok(h) => h,
        Err(_) => return 1,
    };
    let timer = match HighResTimer::new() {
        Ok(t) => t,
        Err(_) => return 1,
    };
    let mut tray = match Tray::new(TrayState::from_settings(&profile.settings, false)) {
        Ok(t) => Some(t),
        Err(_) => return 1,
    };
    let mut ui = Ui::new();

    let now = Instant::now();
    let init_cursor = cursor_pos().unwrap_or((0, 0));
    let mut ctrl = match Controller::new(profile, displays, init_cursor, now, false) {
        Ok(c) => c,
        Err(_) => return 1,
    };

    if ctrl.profile.first_run || open_settings_immediately {
        ctrl.open_settings(&mut ui, now);
    }

    let mut running = true;
    while running {
        if pump_ui_messages(&ui) {
            break;
        }

        let now = Instant::now();

        let mut need_display_refresh = false;
        for ev in native::events() {
            match ev {
                Event::Open => ctrl.open_settings(&mut ui, now),
                Event::Displays => {
                    need_display_refresh = true;
                }
                Event::OverlayDpi { hwnd, dpi_x, dpi_y } => {
                    if ctrl.overlay_dpi_stale(hwnd, dpi_x, dpi_y) {
                        need_display_refresh = true;
                    }
                }
                Event::Drop(opt) => ctrl.handle_desktop_drop(opt, &mut ui, &tray),
                Event::Quit => {
                    running = false;
                    break;
                }
            }
        }
        if !running {
            break;
        }
        if need_display_refresh {
            if let Ok(next) = native::displays() {
                ctrl.refresh_displays(next, &mut ui);
            }
        }

        if let Some(t) = tray.as_mut() {
            for cmd in t.poll() {
                if ctrl.handle_tray_command(cmd, &mut ui, &mut tray, now) {
                    running = false;
                    break;
                }
            }
        }
        if !running {
            break;
        }

        for action in ui.poll() {
            ctrl.handle_ui_action(action, &mut ui, &mut tray, now);
        }

        ctrl.poll_decoders(&mut ui, &tray, now);

        if now.saturating_duration_since(ctrl.last_fs_check) >= FULLSCREEN_POLL_INTERVAL {
            ctrl.last_fs_check = now;
            ctrl.check_fullscreen(native::foreground());
        }

        let pt = cursor_pos().unwrap_or(ctrl.last_cursor);
        let was_d_susp = ctrl
            .desktop_sprite
            .as_ref()
            .is_some_and(|s| s.is_suspended());
        let was_c_susp = ctrl
            .cursor_sprite
            .as_ref()
            .is_some_and(|s| s.is_suspended());
        if ctrl.tick(now, pt, &mut ui).is_err() {
            let now_d_susp = ctrl
                .desktop_sprite
                .as_ref()
                .is_some_and(|s| s.is_suspended());
            let now_c_susp = ctrl
                .cursor_sprite
                .as_ref()
                .is_some_and(|s| s.is_suspended());
            if (!was_d_susp && now_d_susp) || (!was_c_susp && now_c_susp) {
                ctrl.emit_notice(&mut ui, &tray, MSG_RENDER_SUSPENDED, true);
            }
        }

        ctrl.maintain_zorder(now);

        let delay = ctrl.next_wakeup(Instant::now(), &ui);
        instance.wait(&timer, delay);
    }

    ui.close();
    drop(ctrl);
    drop(tray);
    0
}

/// Signals any running GifWalker instance to exit cleanly.
pub fn exit_instance() -> i32 {
    match Instance::acquire(true) {
        Ok(_) => 0,
        Err(_) => 1,
    }
}

/// Captures hidden preview PNGs of the default settings dialog and exits cleanly.
pub fn run_preview(output: Option<&Path>) -> i32 {
    init_dpi_awareness();
    let path = match output {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("preview.png")))
            .unwrap_or_else(|| PathBuf::from("preview.png")),
    };

    let settings = Settings::default();
    let screens: Vec<Screen> = native::displays()
        .map(|list| list.into_iter().map(|d| d.info).collect())
        .unwrap_or_else(|_| {
            vec![Screen {
                id: r"\\.\DISPLAY1".into(),
                label: "螢幕 1　主螢幕　1920 × 1080　60 Hz".into(),
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            }]
        });

    let mut ui = Ui::new();
    if let Ok(desk) = Media::decode(
        &Source::Builtin,
        Role::Desktop,
        settings.size_px as u32,
        || false,
    ) {
        let a = &desk.animation;
        ui.preview(Role::Desktop, a.width, a.height, &a.frames[0].bgra);
    }
    if let Ok(cur) = Media::decode(
        &Source::Builtin,
        Role::Cursor,
        settings.cursor_size_px as u32,
        || false,
    ) {
        let a = &cur.animation;
        ui.preview(Role::Cursor, a.width, a.height, &a.frames[0].bgra);
    }

    match ui.capture(&settings, &screens, &path) {
        Ok(()) => 0,
        Err(_) => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::{RenderFault, MAX_RENDER_RETRIES};
    use std::fs::{self, OpenOptions};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn test_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "gifwalker-app-test-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_solid_gif(w: u16, h: u16, rgb: [u8; 3]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let palette = [0, 0, 0, rgb[0], rgb[1], rgb[2]];
            let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
            let frame =
                gif::Frame::from_indexed_pixels(w, h, vec![1u8; w as usize * h as usize], None);
            enc.write_frame(&frame).unwrap();
        }
        out
    }

    fn make_anim_gif(w: u16, h: u16, frames: usize, delay_cs: u16) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let palette = [0, 0, 0, 220, 60, 60, 60, 200, 90, 60, 120, 220];
            let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
            enc.set_repeat(gif::Repeat::Infinite).unwrap();
            for i in 0..frames {
                let color = (i % 3 + 1) as u8;
                let mut frame = gif::Frame::from_indexed_pixels(
                    w,
                    h,
                    vec![color; w as usize * h as usize],
                    None,
                );
                frame.delay = delay_cs;
                enc.write_frame(&frame).unwrap();
            }
        }
        out
    }

    fn test_displays() -> Vec<Display> {
        vec![Display {
            info: Screen {
                id: r"\\.\DISPLAY1".into(),
                label: "Test Display".into(),
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            area: Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            work: Area {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1040,
            },
            dpi_x: 96,
            dpi_y: 96,
            hz: 60,
        }]
    }

    fn drain_decoders(ctrl: &mut Controller, ui: &mut Ui) {
        let start = Instant::now();
        let tray = None;
        while start.elapsed() < Duration::from_secs(5) {
            ctrl.poll_decoders(ui, &tray, Instant::now());
            if !ctrl.slots.iter().any(|s| s.decoder.is_waiting()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("timed out waiting for decoders");
    }

    #[test]
    fn initial_custom_image_survives_competing_pick_failure_and_cancel() {
        let root = test_dir("init-pick-cancel");
        let prof_dir = root.join("profile");
        let custom_d = make_solid_gif(48, 32, [20, 160, 220]);
        let custom_c = make_solid_gif(36, 36, [220, 120, 20]);
        let pick_c = make_solid_gif(52, 26, [80, 210, 90]);
        let bad_path = root.join("bad.gif");
        let pick_c_path = root.join("pick-c.gif");
        fs::write(&bad_path, b"not a gif").unwrap();
        fs::write(&pick_c_path, &pick_c).unwrap();

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut s = prof.settings.clone();
        s.cursor_enabled = true;
        prof.save(
            s,
            Change::Import(root.join("custom-d.gif"), custom_d.clone()),
            Change::Import(root.join("custom-c.gif"), custom_c.clone()),
        )
        .unwrap();

        let prof = Profile::open_in_place(&prof_dir).unwrap();
        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        // Immediately interrupt Initial decodes before polling.
        ctrl.handle_ui_action(
            Action::Draft(ctrl.profile.settings.clone()),
            &mut ui,
            &mut tray,
            now,
        );
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, bad_path, false),
            &mut ui,
            &mut tray,
            now,
        );
        ctrl.handle_ui_action(
            Action::Select(Role::Cursor, pick_c_path, false),
            &mut ui,
            &mut tray,
            now,
        );

        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(*ctrl.slots[0].saved.bytes, custom_d);
        assert_eq!(ctrl.slots[0].saved.animation.orig_width, 48);
        assert!(ctrl.slots[1]
            .staged
            .as_ref()
            .is_some_and(|m| *m.bytes == pick_c));
        assert_eq!(*ctrl.slots[1].saved.bytes, custom_c);

        // Cancel draft -> cursor reverts to authoritative committed custom_c.
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, Instant::now());
        drain_decoders(&mut ctrl, &mut ui);
        assert!(ctrl.slots[1].staged.is_none());
        assert_eq!(*ctrl.slots[1].saved.bytes, custom_c);
        assert_eq!(*ctrl.effective_cursor_media().bytes, custom_c);
        assert_eq!(*ctrl.slots[0].saved.bytes, custom_d);
    }

    #[test]
    fn initial_custom_image_survives_competing_resize_and_drop_failure() {
        let root = test_dir("init-resize-drop");
        let prof_dir = root.join("profile");
        let custom_d = make_solid_gif(44, 28, [180, 60, 190]);
        let bad_drop = root.join("bad-drop.gif");
        fs::write(&bad_drop, b"GIF89a_broken").unwrap();

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        prof.save(
            prof.settings.clone(),
            Change::Import(root.join("custom-d.gif"), custom_d.clone()),
            Change::Keep,
        )
        .unwrap();

        // 1. Competing Apply resize while Initial is still in-flight.
        let prof = Profile::open_in_place(&prof_dir).unwrap();
        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        let mut resized = ctrl.profile.settings.clone();
        resized.size_px = 144;
        ctrl.handle_ui_action(Action::Apply(resized, false), &mut ui, &mut tray, now);
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(*ctrl.slots[0].saved.bytes, custom_d);
        assert_eq!(ctrl.slots[0].saved.requested, 144);

        // 2. Competing failed Drop while Initial is still in-flight.
        let prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, bad_drop, true),
            &mut ui,
            &mut tray,
            now,
        );
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(*ctrl.slots[0].saved.bytes, custom_d);
        assert_eq!(ctrl.slots[0].saved.requested, 144);
    }

    #[test]
    fn initial_decode_cannot_overwrite_applied_reset() {
        let root = test_dir("init-after-reset");
        let prof_dir = root.join("profile");
        let custom_d = make_anim_gif(64, 48, 8, 5);

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        prof.save(
            prof.settings.clone(),
            Change::Import(root.join("custom-d.gif"), custom_d),
            Change::Keep,
        )
        .unwrap();

        let prof = Profile::open_in_place(&prof_dir).unwrap();
        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        // Give Initial a moment so it may be running or already queued in the channel.
        std::thread::sleep(Duration::from_millis(20));
        ctrl.handle_ui_action(Action::Reset(Role::Desktop), &mut ui, &mut tray, now);
        let next = ctrl.profile.settings.clone();
        ctrl.handle_ui_action(Action::Apply(next, false), &mut ui, &mut tray, now);
        drain_decoders(&mut ctrl, &mut ui);

        assert_eq!(ctrl.slots[0].saved.bytes.as_slice(), media::DEFAULT);
        assert_eq!(ctrl.profile.bytes(Role::Desktop), media::DEFAULT);
    }

    #[test]
    fn pick_running_at_apply_blocks_and_cancel_invalidates_stale_pick() {
        let root = test_dir("pick-apply-block");
        let prof_dir = root.join("profile");
        let initial_d = make_solid_gif(40, 24, [30, 120, 210]);
        let pick_d = make_anim_gif(96, 64, 12, 4);
        let pick_path = root.join("pick-d.gif");
        fs::write(&pick_path, &pick_d).unwrap();

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        prof.save(
            prof.settings.clone(),
            Change::Import(root.join("init-d.gif"), initial_d.clone()),
            Change::Keep,
        )
        .unwrap();

        let prof = Profile::open_in_place(&prof_dir).unwrap();
        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        drain_decoders(&mut ctrl, &mut ui);

        // Start a Pick and immediately click Apply / Save-and-Close before polling.
        let mut draft = ctrl.profile.settings.clone();
        draft.size_px = 160;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, now);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, pick_path.clone(), false),
            &mut ui,
            &mut tray,
            now,
        );
        assert!(ctrl.slots[0].has_pending_import());

        // Save-and-close must be blocked with visible pending status and never save wrong image.
        ctrl.handle_ui_action(Action::Apply(draft.clone(), true), &mut ui, &mut tray, now);
        assert_eq!(ctrl.last_status.as_deref(), Some(MSG_APPLY_PENDING));
        assert!(ctrl.draft.is_some());
        assert_eq!(ctrl.profile.bytes(Role::Desktop), initial_d);
        assert_ne!(ctrl.profile.settings.size_px, 160);

        // Cancel invalidates any in-flight or buffered Pick so next dialog has no stale staged import.
        std::thread::sleep(Duration::from_millis(30));
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, Instant::now());
        drain_decoders(&mut ctrl, &mut ui);
        assert!(ctrl.slots[0].staged.is_none());
        assert!(matches!(ctrl.slots[0].change, Change::Keep));

        // Next dialog Apply saves only committed initial_d, never the cancelled pick_d.
        let mut next_draft = ctrl.profile.settings.clone();
        next_draft.speed_px_per_sec = 110.0;
        ctrl.handle_ui_action(
            Action::Apply(next_draft, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        assert_eq!(ctrl.profile.bytes(Role::Desktop), initial_d);

        // Once Pick finishes and is staged, Save-and-Close commits pick_d cleanly.
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, pick_path, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        drain_decoders(&mut ctrl, &mut ui);
        let save_cfg = ctrl.draft.clone().unwrap();
        ctrl.handle_ui_action(
            Action::Apply(save_cfg, true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        assert!(ctrl.draft.is_none());
        assert_eq!(ctrl.profile.bytes(Role::Desktop), pick_d);
    }

    #[test]
    fn immediate_drop_caches_at_committed_size_and_preserves_other_drafts() {
        let root = test_dir("drop-committed-size");
        let prof_dir = root.join("profile");
        let drop_d = make_solid_gif(48, 32, [200, 80, 40]);
        let drop_c = make_solid_gif(32, 32, [40, 180, 140]);
        let pick_c = make_solid_gif(40, 40, [90, 90, 220]);
        let drop_d_path = root.join("drop-d.gif");
        let drop_c_path = root.join("drop-c.gif");
        let pick_c_path = root.join("pick-c.gif");
        fs::write(&drop_d_path, &drop_d).unwrap();
        fs::write(&drop_c_path, &drop_c).unwrap();
        fs::write(&pick_c_path, &pick_c).unwrap();

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut init = prof.settings.clone();
        init.size_px = 96;
        init.cursor_enabled = true;
        init.cursor_size_px = 64;
        prof.save(init, Change::Keep, Change::Keep).unwrap();

        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (200, 200), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        // Modify unsaved draft sizes and stage a Cursor pick.
        let mut draft = ctrl.profile.settings.clone();
        draft.size_px = 192;
        draft.cursor_size_px = 128;
        draft.speed_px_per_sec = 145.0;
        draft.cursor_offset_x_px = -24;
        ctrl.handle_ui_action(Action::Draft(draft), &mut ui, &mut tray, now);
        ctrl.handle_ui_action(
            Action::Select(Role::Cursor, pick_c_path, false),
            &mut ui,
            &mut tray,
            now,
        );
        drain_decoders(&mut ctrl, &mut ui);
        assert!(matches!(ctrl.slots[1].change, Change::Import(_, _)));

        // Immediate Drop on Desktop must cache at committed size (96), not draft (192),
        // and preserve all unsaved draft fields + Cursor staged pick.
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, drop_d_path, true),
            &mut ui,
            &mut tray,
            now,
        );
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(*ctrl.slots[0].saved.bytes, drop_d);
        assert_eq!(ctrl.slots[0].saved.requested, 96);
        assert_eq!(ctrl.profile.settings.size_px, 96);
        assert!(matches!(ctrl.slots[1].change, Change::Import(_, _)));
        assert!(ctrl.draft.as_ref().is_some_and(|d| {
            d.size_px == 192
                && d.cursor_size_px == 128
                && (d.speed_px_per_sec - 145.0).abs() < 1e-6
                && d.cursor_offset_x_px == -24
        }));

        // Immediate Drop on Cursor must cache at committed size (64), not draft (128).
        ctrl.handle_ui_action(
            Action::Select(Role::Cursor, drop_c_path, true),
            &mut ui,
            &mut tray,
            now,
        );
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(*ctrl.slots[1].saved.bytes, drop_c);
        assert_eq!(ctrl.slots[1].saved.requested, 64);
        assert_eq!(ctrl.profile.settings.cursor_size_px, 64);
        assert!(ctrl
            .draft
            .as_ref()
            .is_some_and(|d| d.size_px == 192 && d.cursor_size_px == 128));

        // Cancelling draft leaves both committed sprites cached at their committed sizes.
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, Instant::now());
        assert_eq!(ctrl.slots[0].saved.requested, 96);
        assert_eq!(ctrl.effective_cursor_media().requested, 64);
    }

    #[test]
    fn render_errors_backoff_bound_retries_and_keep_other_role_responsive() {
        let root = test_dir("render-backoff");
        let prof_dir = root.join("profile");
        // Use a single-frame GIF so position-only ticks deterministically hit the move_to path.
        let solid = make_solid_gif(32, 32, [60, 180, 120]);
        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut init = prof.settings.clone();
        init.desktop_enabled = true;
        init.cursor_enabled = true;
        init.cursor_follow_mode = crate::profile::CursorFollowMode::Instant;
        prof.save(
            init,
            Change::Import(root.join("solid-d.gif"), solid.clone()),
            Change::Import(root.join("solid-c.gif"), solid),
        )
        .unwrap();

        let t0 = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (200, 200), t0, true).unwrap();
        let mut ui = Ui::new();
        drain_decoders(&mut ctrl, &mut ui);

        // Baseline tick succeeds for both roles.
        ctrl.last_fs_check = t0;
        assert!(ctrl.tick(t0, (200, 200), &mut ui).is_ok());

        // 1. Persistent FailPresent on desktop bounds retries, avoids zero-wait spin, keeps cursor responsive.
        ctrl.desktop_sprite = Some(Sprite::new_hidden(&ctrl.slots[0].saved, t0));
        ctrl.desktop_sprite
            .as_mut()
            .unwrap()
            .set_fault(RenderFault::FailPresent);
        ctrl.force_desktop_redraw = true;
        let mut t = t0 + Duration::from_millis(20);
        let mut desktop_errors = 0u32;
        for step in 1..=10 {
            ctrl.last_fs_check = t;
            let cursor_pt = (200 + step * 15, 200 + step * 5);
            let res = ctrl.tick(t, cursor_pt, &mut ui);
            if res.is_err() {
                desktop_errors += 1;
            }
            let wait = ctrl.next_wakeup(t, &ui);
            assert!(
                wait > Duration::ZERO,
                "overdue zero-wait spin at step {step}"
            );
            let cur_pose = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
            assert_eq!(cur_pose.pos, (cursor_pt.0 + 16, cursor_pt.1 + 16));
            t += Duration::from_millis(500);
        }
        let d_sprite = ctrl.desktop_sprite.as_ref().unwrap();
        assert_eq!(desktop_errors, MAX_RENDER_RETRIES);
        assert!(d_sprite.is_suspended());
        assert_eq!(d_sprite.draw_attempts(), MAX_RENDER_RETRIES);

        // 2. Transient FailPresentCount(2) recovers cleanly on the 3rd attempt and presents.
        {
            let ds = ctrl.desktop_sprite.as_mut().unwrap();
            ds.set_fault(RenderFault::FailPresentCount(2));
            ds.resume_from_failure(t);
        }
        ctrl.last_fs_check = t;
        assert!(ctrl.tick(t, (380, 280), &mut ui).is_err());
        assert!(ctrl.next_wakeup(t, &ui) > Duration::ZERO);
        t += Duration::from_millis(60);
        ctrl.last_fs_check = t;
        assert!(ctrl.tick(t, (390, 290), &mut ui).is_err());
        assert!(ctrl.next_wakeup(t, &ui) > Duration::ZERO);
        t += Duration::from_millis(120);
        ctrl.last_fs_check = t;
        assert!(ctrl.tick(t, (400, 300), &mut ui).is_ok());
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().consecutive_failures(),
            0
        );
        assert!(ctrl.desktop_sprite.as_ref().unwrap().window_counters().0 >= 1);

        // 3. Persistent FailMove on desktop (single-frame GIF -> move_to branch) bounds retries & keeps cursor responsive.
        let attempts_before_move = ctrl.desktop_sprite.as_ref().unwrap().draw_attempts();
        ctrl.desktop_sprite
            .as_mut()
            .unwrap()
            .set_fault(RenderFault::FailMove);
        let mut move_errors = 0u32;
        for step in 1..=10 {
            t += Duration::from_millis(500);
            ctrl.last_fs_check = t;
            let cursor_pt = (400 + step * 10, 300);
            let res = ctrl.tick(t, cursor_pt, &mut ui);
            if res.is_err() {
                move_errors += 1;
            }
            assert!(ctrl.next_wakeup(t, &ui) > Duration::ZERO);
            let cur_pose = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
            assert_eq!(cur_pose.pos, (cursor_pt.0 + 16, cursor_pt.1 + 16));
        }
        assert_eq!(move_errors, MAX_RENDER_RETRIES);
        assert!(ctrl.desktop_sprite.as_ref().unwrap().is_suspended());
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().draw_attempts(),
            attempts_before_move + MAX_RENDER_RETRIES
        );

        // 4. Transient FailMoveCount(2) on cursor recovers cleanly while desktop walks.
        {
            let ds = ctrl.desktop_sprite.as_mut().unwrap();
            ds.set_fault(RenderFault::None);
            ds.resume_from_failure(t);
        }
        ctrl.cursor_sprite
            .as_mut()
            .unwrap()
            .set_fault(RenderFault::FailMoveCount(2));
        t += Duration::from_millis(20);
        ctrl.last_fs_check = t;
        assert!(ctrl.tick(t, (520, 320), &mut ui).is_err());
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().consecutive_failures(),
            1
        );
        t += Duration::from_millis(60);
        ctrl.last_fs_check = t;
        assert!(ctrl.tick(t, (540, 320), &mut ui).is_err());
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().consecutive_failures(),
            2
        );
        t += Duration::from_millis(120);
        ctrl.last_fs_check = t;
        assert!(ctrl.tick(t, (560, 320), &mut ui).is_ok());
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().consecutive_failures(),
            0
        );
        assert!(!ctrl.cursor_sprite.as_ref().unwrap().is_suspended());

        // 5. Persistent FailCreate on cursor bounds retries while desktop keeps walking.
        ctrl.cursor_sprite = Some(Sprite::new_hidden(&ctrl.slots[1].saved, t));
        ctrl.cursor_sprite
            .as_mut()
            .unwrap()
            .set_fault(RenderFault::FailCreate);
        let desk_x_before = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap().pos.0;
        for _ in 0..8 {
            t += Duration::from_millis(500);
            ctrl.last_fs_check = t;
            let _ = ctrl.tick(t, (580, 320), &mut ui);
            assert!(ctrl.next_wakeup(t, &ui) > Duration::ZERO);
        }
        assert!(ctrl.cursor_sprite.as_ref().unwrap().is_suspended());
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().draw_attempts(),
            MAX_RENDER_RETRIES
        );
        let desk_x_after = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap().pos.0;
        assert_ne!(
            desk_x_before, desk_x_after,
            "desktop should keep walking while cursor fails"
        );
    }

    #[test]
    fn tray_save_failure_keeps_committed_draft_overlays_consistent_and_notifies() {
        let root = test_dir("tray-save-fail");
        let prof_dir = root.join("profile");
        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut init = prof.settings.clone();
        init.desktop_enabled = true;
        init.cursor_enabled = false;
        init.click_through = true;
        init.topmost = true;
        prof.save(init, Change::Keep, Change::Keep).unwrap();

        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        let mut draft = ctrl.profile.settings.clone();
        draft.size_px = 180;
        ctrl.handle_ui_action(Action::Draft(draft), &mut ui, &mut tray, now);

        // Lock settings.json so atomic rename fails (same Windows mechanism as profile tests).
        #[cfg(windows)]
        let lock = {
            use std::os::windows::fs::OpenOptionsExt;
            OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(ctrl.profile.root().join("settings.json"))
                .unwrap()
        };

        for cmd in [
            TrayCommand::ToggleDesktopEnabled(false),
            TrayCommand::ToggleCursorEnabled(true),
            TrayCommand::ToggleClickThrough(false),
            TrayCommand::ToggleTopmost(false),
        ] {
            ctrl.last_notice = None;
            ctrl.handle_tray_command(cmd, &mut ui, &mut tray, Instant::now());
            assert!(ctrl.profile.settings.desktop_enabled);
            assert!(!ctrl.profile.settings.cursor_enabled);
            assert!(ctrl.profile.settings.click_through);
            assert!(ctrl.profile.settings.topmost);
            assert!(ctrl.draft.as_ref().is_some_and(|d| {
                d.desktop_enabled
                    && !d.cursor_enabled
                    && d.click_through
                    && d.topmost
                    && d.size_px == 180
            }));
            assert!(ctrl.desktop_sprite.is_some());
            assert!(ctrl.cursor_sprite.is_none());
            assert!(matches!(ctrl.last_notice, Some((_, true))));
        }

        #[cfg(windows)]
        drop(lock);

        // Once unlocked, tray toggle persists and updates draft + overlay cleanly.
        ctrl.handle_tray_command(
            TrayCommand::ToggleCursorEnabled(true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        assert!(ctrl.profile.settings.cursor_enabled);
        assert!(ctrl.draft.as_ref().is_some_and(|d| d.cursor_enabled));
        assert!(ctrl.cursor_sprite.is_some());
    }

    #[test]
    fn preview_clocks_release_canceled_pick_and_discarded_media_when_closed() {
        let root = test_dir("preview-lifetime");
        let prof_dir = root.join("profile");
        let pick_d = make_anim_gif(48, 32, 3, 5);
        let pick_c = make_anim_gif(36, 36, 3, 5);
        let saved_d = make_solid_gif(44, 28, [30, 170, 210]);
        let drop_d = make_solid_gif(52, 30, [210, 90, 40]);
        let pick_d_path = root.join("pick-d.gif");
        let pick_c_path = root.join("pick-c.gif");
        let saved_d_path = root.join("saved-d.gif");
        let drop_d_path = root.join("drop-d.gif");
        fs::write(&pick_d_path, &pick_d).unwrap();
        fs::write(&pick_c_path, &pick_c).unwrap();
        fs::write(&saved_d_path, &saved_d).unwrap();
        fs::write(&drop_d_path, &drop_d).unwrap();

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let mut init = prof.settings.clone();
        init.desktop_enabled = false;
        init.cursor_enabled = false;
        prof.save(init, Change::Keep, Change::Keep).unwrap();

        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;

        // No hidden preview clocks should exist before the dialog is opened.
        assert!(ctrl.preview_clocks.iter().all(Option::is_none));

        // 1. Canceled Pick media must be released immediately on Cancel without reopening.
        ctrl.handle_ui_action(
            Action::Draft(ctrl.profile.settings.clone()),
            &mut ui,
            &mut tray,
            now,
        );
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, pick_d_path, false),
            &mut ui,
            &mut tray,
            now,
        );
        ctrl.handle_ui_action(
            Action::Select(Role::Cursor, pick_c_path, false),
            &mut ui,
            &mut tray,
            now,
        );
        drain_decoders(&mut ctrl, &mut ui);

        ctrl.push_preview(Role::Desktop, &mut ui, now, true);
        ctrl.push_preview(Role::Cursor, &mut ui, now, true);
        let weak_pick_d = Arc::downgrade(ctrl.slots[0].staged.as_ref().unwrap());
        let weak_pick_c = Arc::downgrade(ctrl.slots[1].staged.as_ref().unwrap());
        assert_eq!(weak_pick_d.strong_count(), 2);
        assert_eq!(weak_pick_c.strong_count(), 2);

        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, Instant::now());
        assert!(ctrl.preview_clocks.iter().all(Option::is_none));
        assert!(
            weak_pick_d.upgrade().is_none(),
            "canceled desktop pick Arc<Media> remained pinned"
        );
        assert!(
            weak_pick_c.upgrade().is_none(),
            "canceled cursor pick Arc<Media> remained pinned"
        );

        // 2. Save-and-close clears previews so subsequent drops when UI is closed release old media.
        let draft = ctrl.profile.settings.clone();
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, now);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, saved_d_path, false),
            &mut ui,
            &mut tray,
            now,
        );
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.push_preview(Role::Desktop, &mut ui, now, true);
        let weak_saved_d = Arc::downgrade(ctrl.slots[0].staged.as_ref().unwrap());
        assert_eq!(weak_saved_d.strong_count(), 2);

        ctrl.handle_ui_action(
            Action::Apply(draft, true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        assert!(ctrl.preview_clocks.iter().all(Option::is_none));
        assert_eq!(weak_saved_d.strong_count(), 1);

        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, drop_d_path, true),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        drain_decoders(&mut ctrl, &mut ui);
        assert!(ctrl.preview_clocks.iter().all(Option::is_none));
        assert!(
            weak_saved_d.upgrade().is_none(),
            "discarded saved Arc<Media> remained pinned after drop while UI closed"
        );

        // 3. Reset/Apply when UI is closed must not create hidden preview clocks.
        ctrl.handle_ui_action(
            Action::Reset(Role::Desktop),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        assert!(ctrl.preview_clocks.iter().all(Option::is_none));
        let next = ctrl.profile.settings.clone();
        ctrl.handle_ui_action(
            Action::Apply(next, false),
            &mut ui,
            &mut tray,
            Instant::now(),
        );
        assert!(ctrl.preview_clocks.iter().all(Option::is_none));
    }

    #[test]
    fn desktop_live_preview_updates_all_fields_and_cancel_reverts_preserving_tray_and_drop() {
        use crate::profile::{SourceFacing, WalkMode};
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TRANSPARENT,
        };

        let root = test_dir("desktop-live-preview");
        let prof_dir = root.join("profile");
        let committed_gif = make_solid_gif(40, 40, [40, 120, 220]);
        let pick_gif = make_solid_gif(80, 40, [220, 120, 40]); // 2:1 aspect
        let drop_gif = make_solid_gif(60, 30, [60, 210, 110]); // 2:1 aspect, distinct bytes
        let pick_path = root.join("pick.gif");
        let drop_path = root.join("drop.gif");
        fs::write(&pick_path, &pick_gif).unwrap();
        fs::write(&drop_path, &drop_gif).unwrap();

        let mut displays = test_displays();
        displays.push(Display {
            info: Screen {
                id: r"\\.\DISPLAY2".into(),
                label: "Secondary".into(),
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            area: Area {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            work: Area {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1040,
            },
            dpi_x: 96,
            dpi_y: 96,
            hz: 60,
        });

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let init = Settings {
            desktop_enabled: true,
            cursor_enabled: false,
            size_px: 72,
            speed_px_per_sec: 80.0,
            mode: WalkMode::Taskbar,
            vertical_offset_px: 0,
            clip_at_taskbar: true,
            original_facing: SourceFacing::Right,
            screen_id: r"\\.\DISPLAY1".into(),
            click_through: true,
            topmost: true,
            ..Settings::default()
        };
        prof.save(
            init,
            Change::Import(root.join("committed.gif"), committed_gif.clone()),
            Change::Keep,
        )
        .unwrap();

        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, displays, (100, 100), t, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let base_pose = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(base_pose.size, (72, 72));
        assert_eq!(base_pose.visible, 72);
        assert_eq!(base_pose.pos.1, 1040 - 72);
        assert!(!base_pose.flip);
        assert!(base_pose.pass && base_pose.top);

        // 1. Live draft: size, vertical clip, direction, topmost, click-through
        let mut draft = ctrl.profile.settings.clone();
        draft.size_px = 144;
        draft.vertical_offset_px = 40;
        draft.clip_at_taskbar = true;
        draft.original_facing = SourceFacing::Left;
        draft.topmost = false;
        draft.click_through = false;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let p1 = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(p1.size, (144, 144));
        assert_eq!(p1.visible, 104); // 144 - 40 clipped at taskbar bottom 1040
        assert!(p1.flip);
        assert!(!p1.top && !p1.pass);
        let hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap();
        let exstyle = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
        assert_eq!(exstyle & WS_EX_TRANSPARENT, 0);

        // Unclip at taskbar -> full height visible, shifted down into taskbar area.
        draft.clip_at_taskbar = false;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let p_unclip = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(p_unclip.visible, 144);
        assert_eq!(p_unclip.pos.1, 1040 - 144 + 40);

        // 2. Live draft: custom range, speed, and secondary monitor position
        draft.mode = WalkMode::CustomSegment;
        draft.custom_left_px = 200;
        draft.custom_right_px = 520;
        draft.custom_baseline_y_px = 600;
        draft.size_px = 64;
        draft.speed_px_per_sec = 320.0;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let p_range1 = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert!(p_range1.pos.0 >= 200 && p_range1.pos.0 <= 520 - 64);
        assert_eq!(p_range1.pos.1, 600 - 64);
        let x_before_fast = ctrl.walker.x();
        t += Duration::from_millis(50);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let fast_delta = (ctrl.walker.x() - x_before_fast).abs();
        assert!(
            fast_delta > 12.0,
            "expected live draft speed 320px/s to move ~16px in 50ms, got {fast_delta}"
        );

        // Secondary monitor negative X
        draft.mode = WalkMode::Taskbar;
        draft.screen_id = r"\\.\DISPLAY2".into();
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let p_mon2 = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert!(
            p_mon2.pos.0 < 0,
            "expected negative X on secondary monitor, got {}",
            p_mon2.pos.0
        );

        // 3. Live draft: staged image (Pick 2:1 aspect) & Reset
        draft.screen_id = r"\\.\DISPLAY1".into();
        draft.size_px = 80;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, pick_path.clone(), false),
            &mut ui,
            &mut tray,
            t,
        );
        drain_decoders(&mut ctrl, &mut ui);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        assert_eq!(*ctrl.effective_desktop_media().bytes, pick_gif);
        let p_pick = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(p_pick.size, (160, 80));

        ctrl.handle_ui_action(Action::Reset(Role::Desktop), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        assert_eq!(
            ctrl.effective_desktop_media().bytes.as_slice(),
            media::DEFAULT
        );

        // 4. Live draft: visibility off -> sprite hidden, back on -> sprite restored
        draft.desktop_enabled = false;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        assert!(ctrl.desktop_sprite.is_none());
        draft.desktop_enabled = true;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        assert!(ctrl.desktop_sprite.is_some());

        // 5. While draft is open: tray toggle commits topmost=false, drop commits drop_gif without persisting draft
        ctrl.handle_tray_command(TrayCommand::ToggleTopmost(false), &mut ui, &mut tray, t);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, drop_path, true),
            &mut ui,
            &mut tray,
            t,
        );
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(*ctrl.slots[0].saved.bytes, drop_gif);
        assert_eq!(ctrl.slots[0].saved.requested, 72); // committed size, not draft 80

        // 6. Cancel reverts all draft values while keeping tray toggle (topmost=false) & dropped GIF
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        let p_cancel = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(p_cancel.size, (144, 72)); // drop_gif is 2:1 at committed size 72
        assert_eq!(p_cancel.visible, 72);
        assert_eq!(p_cancel.pos.1, 1040 - 72);
        assert!(p_cancel.pos.0 >= 0);
        assert!(!p_cancel.top); // tray toggle preserved
        assert!(p_cancel.pass); // reverted to committed click_through=true
        assert!(!ctrl.profile.settings.topmost);
        assert_eq!(ctrl.profile.settings.size_px, 72);
        assert_eq!(ctrl.profile.settings.original_facing, SourceFacing::Right);
        assert_eq!(ctrl.profile.bytes(Role::Desktop), drop_gif);

        // 7. Apply commits live draft & staged image to disk
        let mut commit_draft = ctrl.profile.settings.clone();
        commit_draft.size_px = 100;
        commit_draft.vertical_offset_px = 20;
        commit_draft.click_through = false;
        commit_draft.original_facing = SourceFacing::Left;
        ctrl.handle_ui_action(Action::Draft(commit_draft.clone()), &mut ui, &mut tray, t);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, pick_path, false),
            &mut ui,
            &mut tray,
            t,
        );
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.handle_ui_action(Action::Apply(commit_draft, true), &mut ui, &mut tray, t);
        let reloaded = Profile::open_in_place(&prof_dir).unwrap();
        assert_eq!(reloaded.settings.size_px, 100);
        assert_eq!(reloaded.settings.vertical_offset_px, 20);
        assert!(!reloaded.settings.click_through);
        assert_eq!(reloaded.settings.original_facing, SourceFacing::Left);
        assert_eq!(reloaded.bytes(Role::Desktop), pick_gif);
    }

    #[test]
    fn desktop_live_preview_preserves_pause_semantics_across_draft_cancel_and_apply() {
        use crate::profile::{SourceFacing, WalkMode};

        let root = test_dir("desktop-live-pause");
        let prof_dir = root.join("profile");
        let anim = make_anim_gif(40, 40, 4, 4); // 4 frames, 40ms each

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let init = Settings {
            desktop_enabled: true,
            size_px: 72,
            speed_px_per_sec: 120.0,
            original_facing: SourceFacing::Right,
            ..Settings::default()
        };
        prof.save(
            init,
            Change::Import(root.join("anim.gif"), anim),
            Change::Keep,
        )
        .unwrap();

        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), t, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();

        // Pause desktop motion and record exact position & facing.
        ctrl.handle_tray_command(TrayCommand::TogglePause(true), &mut ui, &mut tray, t);
        assert!(ctrl.paused);
        let paused_x = ctrl.walker.x();
        let paused_facing = ctrl.walker.facing_right();
        let bounces_before = ctrl.walker.bounces;

        // Live draft changes speed, size, facing, vertical clip while paused.
        let mut draft = ctrl.profile.settings.clone();
        draft.size_px = 120;
        draft.speed_px_per_sec = 400.0;
        draft.original_facing = SourceFacing::Left;
        draft.vertical_offset_px = 30;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);

        let mut seen_frames = std::collections::BTreeSet::new();
        for _ in 0..8 {
            t += Duration::from_millis(45);
            ctrl.tick(t, (100, 100), &mut ui).unwrap();
            seen_frames.insert(ctrl.desktop_sprite.as_ref().unwrap().frame_index());
        }
        assert!(
            seen_frames.len() >= 2,
            "GIF animation must continue playing while paused during live draft"
        );
        assert!(ctrl.paused);
        assert!((ctrl.walker.x() - paused_x).abs() < 1e-6);
        assert_eq!(ctrl.walker.facing_right(), paused_facing);
        assert_eq!(ctrl.walker.bounces, bounces_before);
        let p_draft = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(p_draft.size, (120, 120));
        assert_eq!(p_draft.visible, 90);
        assert!(p_draft.flip); // original_facing Left flips immediately even while paused

        // Live draft narrows range so X clamps without bouncing/flipping travel direction.
        draft.mode = WalkMode::CustomSegment;
        draft.custom_left_px = 100;
        draft.custom_right_px = 300;
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        t += Duration::from_millis(45);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        assert!(ctrl.walker.x() <= 300.0 - 120.0 + 1e-6);
        assert_eq!(ctrl.walker.facing_right(), paused_facing);
        assert_eq!(ctrl.walker.bounces, bounces_before);

        // Cancel restores pre-draft paused X and keeps pause active + animation advancing.
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, t);
        t += Duration::from_millis(45);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        assert!(ctrl.paused);
        assert!(
            (ctrl.walker.x() - paused_x).abs() < 1e-6,
            "Cancel should restore paused X ({paused_x}), got {}",
            ctrl.walker.x()
        );
        assert_eq!(ctrl.walker.bounces, bounces_before);

        // Apply while paused keeps pause active and commits changes.
        let mut next = ctrl.profile.settings.clone();
        next.size_px = 96;
        ctrl.handle_ui_action(Action::Apply(next, true), &mut ui, &mut tray, t);
        t += Duration::from_millis(45);
        ctrl.tick(t, (100, 100), &mut ui).unwrap();
        assert!(ctrl.paused);
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap().size,
            (96, 96)
        );
        assert!((ctrl.walker.x() - paused_x).abs() < 1e-6);
    }

    #[test]
    fn startup_toggle_only_on_explicit_changed_apply_and_failure_reverts_consistently() {
        use std::sync::{
            atomic::{AtomicBool, Ordering as AtomicOrdering},
            Mutex,
        };

        let root = test_dir("prod-startup-toggle");
        let prod_dir = root.join("GifWalker");
        let prof = Profile::open_in_place(&prod_dir).unwrap();
        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        // Hidden tests default to no real registry hook.
        assert!(ctrl.startup_sync.is_none());

        let calls = Arc::new(Mutex::new(Vec::<bool>::new()));
        let fail_flag = Arc::new(AtomicBool::new(false));
        {
            let calls = calls.clone();
            let fail_flag = fail_flag.clone();
            ctrl.set_startup_sync(move |enabled| {
                calls.lock().unwrap().push(enabled);
                if fail_flag.load(AtomicOrdering::Acquire) {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "mock registry failure",
                    ))
                } else {
                    Ok(())
                }
            });
        }

        let mut ui = Ui::new();
        let mut tray = None;

        // 1. Draft and Cancel changing start_with_windows must never invoke helper.
        let mut draft = ctrl.profile.settings.clone();
        draft.start_with_windows = true;
        ctrl.handle_ui_action(Action::Draft(draft), &mut ui, &mut tray, now);
        ctrl.handle_ui_action(Action::Cancel, &mut ui, &mut tray, now);
        assert!(calls.lock().unwrap().is_empty());

        // 2. Apply with unchanged start_with_windows must never invoke helper.
        let mut unchanged = ctrl.profile.settings.clone();
        unchanged.size_px = 96;
        ctrl.handle_ui_action(Action::Apply(unchanged, false), &mut ui, &mut tray, now);
        assert!(calls.lock().unwrap().is_empty());
        assert_eq!(ctrl.last_status.as_deref(), Some(MSG_APPLIED));

        // 3. Apply when profile.save fails must never invoke helper.
        {
            use std::os::windows::fs::OpenOptionsExt;
            let _lock = OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(ctrl.profile.root().join("settings.json"))
                .unwrap();
            let mut locked_try = ctrl.profile.settings.clone();
            locked_try.start_with_windows = true;
            ctrl.handle_ui_action(Action::Apply(locked_try, false), &mut ui, &mut tray, now);
        }
        assert!(calls.lock().unwrap().is_empty());
        assert!(!ctrl.profile.settings.start_with_windows);

        // 4. Explicit changed Apply (false -> true) invokes helper once and commits cleanly.
        let mut enable = ctrl.profile.settings.clone();
        enable.start_with_windows = true;
        ctrl.handle_ui_action(Action::Apply(enable, false), &mut ui, &mut tray, now);
        assert_eq!(*calls.lock().unwrap(), vec![true]);
        assert!(ctrl.profile.settings.start_with_windows);
        assert_eq!(ctrl.last_status.as_deref(), Some(MSG_APPLIED));

        // 5. Failing helper on changed Apply (true -> false) reverts memory + disk + draft & keeps .bak clean.
        let before_fail_primary = fs::read(prod_dir.join("settings.json")).unwrap();
        fail_flag.store(true, AtomicOrdering::Release);
        let mut disable_fail = ctrl.profile.settings.clone();
        disable_fail.start_with_windows = false;
        disable_fail.size_px = 128;
        ctrl.handle_ui_action(Action::Apply(disable_fail, false), &mut ui, &mut tray, now);
        assert_eq!(*calls.lock().unwrap(), vec![true, false]);
        assert!(ctrl.profile.settings.start_with_windows);
        assert_eq!(ctrl.profile.settings.size_px, 128);
        assert!(ctrl
            .draft
            .as_ref()
            .is_some_and(|d| d.start_with_windows && d.size_px == 128));
        assert_eq!(
            fs::read(prod_dir.join("settings.json.bak")).unwrap(),
            before_fail_primary
        );
        let reopened = Profile::open_in_place(&prod_dir).unwrap();
        assert!(reopened.settings.start_with_windows);
        assert_eq!(reopened.settings.size_px, 128);
        assert_eq!(ctrl.last_status.as_deref(), Some(MSG_STARTUP_FAILED));
        assert!(matches!(ctrl.last_notice, Some((ref m, true)) if m == MSG_STARTUP_FAILED));

        // 6. Succeeding helper on changed Apply (true -> false) commits cleanly.
        fail_flag.store(false, AtomicOrdering::Release);
        let mut disable_ok = ctrl.profile.settings.clone();
        disable_ok.start_with_windows = false;
        ctrl.handle_ui_action(Action::Apply(disable_ok, true), &mut ui, &mut tray, now);
        assert_eq!(*calls.lock().unwrap(), vec![true, false, false]);
        assert!(!ctrl.profile.settings.start_with_windows);
        assert!(ctrl.draft.is_none());
        let reopened2 = Profile::open_in_place(&prod_dir).unwrap();
        assert!(!reopened2.settings.start_with_windows);
    }

    #[test]
    fn startup_sync_and_json_rollback_both_fail_reports_distinct_truthful_message() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::Mutex;

        let root = test_dir("prod-startup-rollback-fail");
        let prod_dir = root.join("GifWalker");
        let prof = Profile::open_in_place(&prod_dir).unwrap();
        let now = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (100, 100), now, true).unwrap();
        assert!(ctrl.startup_sync.is_none());

        let mut ui = Ui::new();
        let mut tray = None;

        // Establish an initial saved profile without invoking startup sync.
        let mut baseline = ctrl.profile.settings.clone();
        baseline.size_px = 96;
        ctrl.handle_ui_action(Action::Apply(baseline, false), &mut ui, &mut tray, now);
        assert_eq!(ctrl.profile.settings.size_px, 96);
        assert!(!ctrl.profile.settings.start_with_windows);
        assert_eq!(ctrl.last_status.as_deref(), Some(MSG_APPLIED));

        // Inject a failing startup sync that locks settings.json without FILE_SHARE_DELETE
        // so the subsequent atomic_write in profile.revert_startup fails deterministically.
        let calls = Arc::new(Mutex::new(Vec::<bool>::new()));
        let held_lock = Arc::new(Mutex::new(Option::<fs::File>::None));
        let settings_path = ctrl.profile.root().join("settings.json");
        {
            let calls = calls.clone();
            let held_lock = held_lock.clone();
            let settings_path = settings_path.clone();
            ctrl.set_startup_sync(move |enabled| {
                calls.lock().unwrap().push(enabled);
                let lock = OpenOptions::new()
                    .read(true)
                    .share_mode(3)
                    .open(&settings_path)
                    .unwrap();
                *held_lock.lock().unwrap() = Some(lock);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "mock registry failure",
                ))
            });
        }

        let mut next = ctrl.profile.settings.clone();
        next.size_px = 144;
        next.start_with_windows = true;
        ctrl.handle_ui_action(Action::Apply(next, false), &mut ui, &mut tray, now);

        // Release injected file lock before reopening the profile from disk.
        held_lock.lock().unwrap().take();

        // Sync must run once only (no silent extra registry writes).
        assert_eq!(*calls.lock().unwrap(), vec![true]);

        // Status and notice must use a distinct message that does not claim restored.
        assert_ne!(MSG_STARTUP_ROLLBACK_FAILED, MSG_STARTUP_FAILED);
        assert!(!MSG_STARTUP_ROLLBACK_FAILED.contains("已還原"));
        assert_eq!(
            ctrl.last_status.as_deref(),
            Some(MSG_STARTUP_ROLLBACK_FAILED)
        );
        assert!(matches!(
            ctrl.last_notice,
            Some((ref m, true)) if m == MSG_STARTUP_ROLLBACK_FAILED
        ));

        // Other settings are preserved and state truthfully reflects persisted JSON.
        assert_eq!(ctrl.profile.settings.size_px, 144);
        assert!(ctrl.profile.settings.start_with_windows);
        assert!(ctrl
            .draft
            .as_ref()
            .is_some_and(|d| d.size_px == 144 && d.start_with_windows));

        let reopened = Profile::open_in_place(&prod_dir).unwrap();
        assert_eq!(reopened.settings.size_px, 144);
        assert!(reopened.settings.start_with_windows);
    }

    #[test]
    fn instance_identities_are_isolated_by_namespace() {
        assert_eq!(native::INSTANCE_PREFIX, r"Local\GifWalker");

        let pid = std::process::id();
        let ns_a = format!(r"Local\GifWalker-UnitTest-A-{pid}");
        let ns_b = format!(r"Local\GifWalker-UnitTest-B-{pid}");
        let _ = native::events();

        let inst_a = Instance::acquire_named(&ns_a, false)
            .unwrap()
            .expect("acquire namespace A");
        let inst_b = Instance::acquire_named(&ns_b, false)
            .unwrap()
            .expect("acquire namespace B");

        // Signaling namespace B must never signal namespace A.
        assert!(Instance::acquire_named(&ns_b, true).unwrap().is_none());
        inst_a.poll_signals();
        assert!(native::events().is_empty());
        inst_b.poll_signals();
        assert_eq!(native::events(), vec![Event::Quit]);

        // Signaling namespace A signals namespace A only.
        assert!(Instance::acquire_named(&ns_a, true).unwrap().is_none());
        inst_b.poll_signals();
        assert!(native::events().is_empty());
        inst_a.poll_signals();
        assert_eq!(native::events(), vec![Event::Quit]);
    }

    #[derive(Clone, Copy)]
    enum MockRestoreBehavior {
        AlwaysRecover,
        RequireBounceForNormalAbove,
        Immovable,
    }

    struct MockHwndState {
        visible: bool,
        iconic: bool,
        has_topmost_flag: bool,
        above: Vec<native::AboveWindow>,
        behavior: MockRestoreBehavior,
    }

    impl MockHwndState {
        fn healthy() -> Self {
            Self {
                visible: true,
                iconic: false,
                has_topmost_flag: true,
                above: Vec::new(),
                behavior: MockRestoreBehavior::AlwaysRecover,
            }
        }
    }

    struct MockTopmostOps {
        states: std::collections::HashMap<usize, MockHwndState>,
        inspects: Vec<usize>,
        restores: Vec<(usize, native::TopmostRestoreAction)>,
    }

    impl MockTopmostOps {
        fn new() -> Self {
            Self {
                states: std::collections::HashMap::new(),
                inspects: Vec::new(),
                restores: Vec::new(),
            }
        }

        fn set(&mut self, hwnd: windows_sys::Win32::Foundation::HWND, state: MockHwndState) {
            self.states.insert(hwnd as usize, state);
        }
    }

    impl native::TopmostOps for MockTopmostOps {
        unsafe fn inspect(
            &mut self,
            hwnd: windows_sys::Win32::Foundation::HWND,
        ) -> native::TopmostSnapshot {
            let key = hwnd as usize;
            self.inspects.push(key);
            let st = self
                .states
                .get(&key)
                .expect("mock hwnd state must be registered");
            let normal_window_above = if st.visible && !st.iconic && st.has_topmost_flag {
                native::find_normal_window_above(&st.above)
            } else {
                None
            };
            native::TopmostSnapshot {
                visible: st.visible,
                iconic: st.iconic,
                has_topmost_flag: st.has_topmost_flag,
                normal_window_above,
            }
        }

        unsafe fn restore(
            &mut self,
            hwnd: windows_sys::Win32::Foundation::HWND,
            action: native::TopmostRestoreAction,
        ) {
            let key = hwnd as usize;
            self.restores.push((key, action));
            let st = self
                .states
                .get_mut(&key)
                .expect("mock hwnd state must be registered");
            if matches!(st.behavior, MockRestoreBehavior::Immovable) {
                return;
            }
            match action {
                native::TopmostRestoreAction::ShowAndAssertTopmost => {
                    st.visible = true;
                    st.iconic = false;
                    st.has_topmost_flag = true;
                    if matches!(st.behavior, MockRestoreBehavior::AlwaysRecover) {
                        st.above
                            .retain(|w| !native::is_offending_normal_window_above(w));
                    }
                }
                native::TopmostRestoreAction::AssertTopmost => {
                    st.has_topmost_flag = true;
                    if matches!(st.behavior, MockRestoreBehavior::AlwaysRecover) {
                        st.above
                            .retain(|w| !native::is_offending_normal_window_above(w));
                    }
                }
                native::TopmostRestoreAction::BounceTopmost => {
                    st.has_topmost_flag = true;
                    st.above
                        .retain(|w| !native::is_offending_normal_window_above(w));
                }
            }
        }
    }

    fn make_above(
        hwnd: usize,
        class_name: &str,
        topmost: bool,
        visible: bool,
        iconic: bool,
        cloaked: bool,
    ) -> native::AboveWindow {
        native::AboveWindow {
            hwnd,
            visible,
            iconic,
            topmost,
            cloaked,
            empty_rect: false,
            child: false,
            class_name: class_name.to_owned(),
        }
    }

    fn open_both_enabled_profile(name: &str, desktop_topmost: bool) -> Profile {
        let root = test_dir(name);
        let mut prof = Profile::open_in_place(&root.join("GifWalker")).unwrap();
        let mut s = prof.settings.clone();
        s.desktop_enabled = true;
        s.cursor_enabled = true;
        s.topmost = desktop_topmost;
        prof.save(s, Change::Keep, Change::Keep).unwrap();
        prof
    }

    #[test]
    fn zorder_lost_flag_recovers_cursor_and_topmost_desktop_without_per_frame_spam() {
        let prof = open_both_enabled_profile("zorder-lost-flag", true);
        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (200, 200), t, true).unwrap();
        let mut ui = Ui::new();
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        let d_hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap();
        let c_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap();
        let d_pose_before = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        let c_pose_before = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();

        let mut ops = MockTopmostOps::new();
        ops.set(
            d_hwnd,
            MockHwndState {
                has_topmost_flag: false,
                ..MockHwndState::healthy()
            },
        );
        ops.set(
            c_hwnd,
            MockHwndState {
                has_topmost_flag: false,
                ..MockHwndState::healthy()
            },
        );

        // Within ZORDER_CHECK_INTERVAL: throttled (no per-frame enumeration or forcing).
        t += Duration::from_millis(16);
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Throttled,
                TopmostCheckOutcome::Throttled
            )
        );
        assert!(ops.inspects.is_empty());
        assert!(ops.restores.is_empty());

        // Once interval elapses, both roles detect lost WS_EX_TOPMOST and restore cleanly.
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Restored(TopmostDrift::TopmostFlagLost),
                TopmostCheckOutcome::Restored(TopmostDrift::TopmostFlagLost),
            )
        );
        assert_eq!(
            ops.restores,
            vec![
                (d_hwnd as usize, native::TopmostRestoreAction::AssertTopmost),
                (c_hwnd as usize, native::TopmostRestoreAction::AssertTopmost),
            ]
        );
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap(),
            d_pose_before
        );
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap(),
            c_pose_before
        );

        // Next due check sees Healthy and performs zero restores.
        ops.restores.clear();
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (TopmostCheckOutcome::Healthy, TopmostCheckOutcome::Healthy)
        );
        assert!(ops.restores.is_empty());
    }

    #[test]
    fn zorder_intact_flag_with_normal_window_above_detects_and_escalates_bounce() {
        let prof = open_both_enabled_profile("zorder-intact-flag-normal-above", true);
        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (240, 240), t, true).unwrap();
        let mut ui = Ui::new();
        ctrl.tick(t, (240, 240), &mut ui).unwrap();

        let d_hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap();
        let c_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap();

        // Reproduce live evidence: WS_EX_TOPMOST still true, yet rank 8/9 with
        // normal non-topmost editor & ordinary maximized window above overlays.
        let drifted_above = vec![
            make_above(101, "Shell_TrayWnd", true, true, false, false),
            make_above(102, "Chrome_WidgetWin_1", false, true, false, false),
            make_above(103, "Notepad", false, true, false, false),
        ];

        let mut ops = MockTopmostOps::new();
        // Desktop recovers on gentle AssertTopmost; Cursor simulates stale-flag no-op
        // requiring BounceTopmost (HWND_NOTOPMOST -> HWND_TOPMOST).
        ops.set(
            d_hwnd,
            MockHwndState {
                has_topmost_flag: true,
                above: drifted_above.clone(),
                behavior: MockRestoreBehavior::AlwaysRecover,
                ..MockHwndState::healthy()
            },
        );
        ops.set(
            c_hwnd,
            MockHwndState {
                has_topmost_flag: true,
                above: drifted_above,
                behavior: MockRestoreBehavior::RequireBounceForNormalAbove,
                ..MockHwndState::healthy()
            },
        );

        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Restored(TopmostDrift::NormalWindowAbove(102)),
                TopmostCheckOutcome::Restored(TopmostDrift::NormalWindowAbove(102)),
            )
        );
        assert_eq!(
            ops.restores,
            vec![
                (d_hwnd as usize, native::TopmostRestoreAction::AssertTopmost),
                (c_hwnd as usize, native::TopmostRestoreAction::AssertTopmost),
                (c_hwnd as usize, native::TopmostRestoreAction::BounceTopmost),
            ]
        );

        // Win+D Show Desktop raising WorkerW above cursor overlay is also detected & recovered.
        ops.restores.clear();
        ops.set(
            c_hwnd,
            MockHwndState {
                has_topmost_flag: true,
                above: vec![make_above(201, "WorkerW", false, true, false, false)],
                behavior: MockRestoreBehavior::AlwaysRecover,
                ..MockHwndState::healthy()
            },
        );
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Healthy,
                TopmostCheckOutcome::Restored(TopmostDrift::NormalWindowAbove(201)),
            )
        );
        assert_eq!(
            ops.restores,
            vec![(c_hwnd as usize, native::TopmostRestoreAction::AssertTopmost)]
        );
    }

    #[test]
    fn zorder_healthy_ignores_legitimate_topmost_system_cloaked_and_bounds_immovable_retries() {
        let prof = open_both_enabled_profile("zorder-healthy-and-bounded", true);
        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (200, 200), t, true).unwrap();
        let mut ui = Ui::new();
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        let d_hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap();
        let c_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap();

        // Legitimate topmost apps, system/shell UI, cloaked UWP, hidden, minimized,
        // empty-rect, and child windows must NEVER trigger restoration or fighting.
        let mut benign_above = vec![
            make_above(301, "OtherTopmostApp", true, true, false, false),
            make_above(302, "Shell_TrayWnd", false, true, false, false),
            make_above(303, "Windows.UI.Core.CoreWindow", false, true, false, false),
            make_above(
                304,
                "XamlExplorerHostIslandWindow",
                false,
                true,
                false,
                false,
            ),
            make_above(305, "MultitaskingViewFrame", false, true, false, false),
            make_above(306, "ApplicationFrameWindow", false, true, false, true), // cloaked
            make_above(307, "Notepad", false, false, false, false),              // hidden
            make_above(308, "Chrome_WidgetWin_1", false, true, true, false),     // minimized
            make_above(309, "#32768", false, true, false, false),                // menu
            make_above(310, "tooltips_class32", false, true, false, false),
            native::AboveWindow {
                hwnd: 311,
                visible: true,
                iconic: false,
                topmost: false,
                cloaked: false,
                empty_rect: true,
                child: false,
                class_name: "ZeroRectHelper".to_owned(),
            },
            native::AboveWindow {
                hwnd: 312,
                visible: true,
                iconic: false,
                topmost: false,
                cloaked: false,
                empty_rect: false,
                child: true,
                class_name: "ChildHost".to_owned(),
            },
        ];
        // Also verify MAX_ZORDER_WALK bounds scanning strictly.
        let mut deep_stack = Vec::with_capacity(native::MAX_ZORDER_WALK + 2);
        for i in 0..native::MAX_ZORDER_WALK {
            deep_stack.push(make_above(
                1000 + i,
                "TopmostPeer",
                true,
                true,
                false,
                false,
            ));
        }
        deep_stack.push(make_above(9999, "Notepad", false, true, false, false));
        assert_eq!(native::find_normal_window_above(&deep_stack), None);

        let mut ops = MockTopmostOps::new();
        ops.set(
            d_hwnd,
            MockHwndState {
                above: benign_above.clone(),
                ..MockHwndState::healthy()
            },
        );
        benign_above.push(make_above(
            d_hwnd as usize,
            "GifWalker.Layered",
            true,
            true,
            false,
            false,
        ));
        ops.set(
            c_hwnd,
            MockHwndState {
                above: benign_above,
                ..MockHwndState::healthy()
            },
        );

        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (TopmostCheckOutcome::Healthy, TopmostCheckOutcome::Healthy)
        );
        assert!(ops.restores.is_empty());

        // Immovable blocker triggers bounded retries with exponential backoff and cooldown.
        ops.set(
            c_hwnd,
            MockHwndState {
                above: vec![make_above(401, "UnknownBandUi", false, true, false, false)],
                behavior: MockRestoreBehavior::Immovable,
                ..MockHwndState::healthy()
            },
        );

        // Attempt 1 (Assert + Bounce) fails -> backoff 1s
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops).1,
            TopmostCheckOutcome::Failed(TopmostDrift::NormalWindowAbove(401))
        );
        assert_eq!(ops.restores.len(), 2);

        // 500ms later: deferred (0 restores)
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops).1,
            TopmostCheckOutcome::Deferred(TopmostDrift::NormalWindowAbove(401))
        );
        assert_eq!(ops.restores.len(), 2);

        // +500ms (total 1s): attempt 2 fails -> backoff 2s
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops).1,
            TopmostCheckOutcome::Failed(TopmostDrift::NormalWindowAbove(401))
        );
        assert_eq!(ops.restores.len(), 4);

        // +2s: attempt 3 (MAX_ZORDER_RETRIES) fails -> 30s cooldown
        t += Duration::from_secs(2);
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops).1,
            TopmostCheckOutcome::Failed(TopmostDrift::NormalWindowAbove(401))
        );
        assert_eq!(ops.restores.len(), 6);

        // During 30s cooldown: repeated checks stay Deferred with ZERO extra restores.
        for _ in 0..10 {
            t += Duration::from_secs(2);
            assert_eq!(
                ctrl.maintain_zorder_with(t, &mut ops).1,
                TopmostCheckOutcome::Deferred(TopmostDrift::NormalWindowAbove(401))
            );
        }
        assert_eq!(ops.restores.len(), 6);

        // If a different real normal window appears, backoff resets and recovers immediately.
        ops.set(
            c_hwnd,
            MockHwndState {
                above: vec![make_above(402, "Notepad", false, true, false, false)],
                behavior: MockRestoreBehavior::AlwaysRecover,
                ..MockHwndState::healthy()
            },
        );
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops).1,
            TopmostCheckOutcome::Restored(TopmostDrift::NormalWindowAbove(402))
        );
    }

    #[test]
    fn zorder_desktop_opt_out_committed_and_draft_preserves_cursor_topmost() {
        let prof = open_both_enabled_profile("zorder-opt-out", false);

        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (200, 200), t, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        let d_hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap();
        let c_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap();

        let mut ops = MockTopmostOps::new();
        ops.set(
            d_hwnd,
            MockHwndState {
                has_topmost_flag: false,
                above: vec![make_above(501, "Notepad", false, true, false, false)],
                ..MockHwndState::healthy()
            },
        );
        ops.set(
            c_hwnd,
            MockHwndState {
                has_topmost_flag: true,
                above: vec![make_above(501, "Notepad", false, true, false, false)],
                ..MockHwndState::healthy()
            },
        );

        // Committed desktop top=false: desktop is Skipped (never promoted), cursor restores.
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Skipped,
                TopmostCheckOutcome::Restored(TopmostDrift::NormalWindowAbove(501)),
            )
        );
        assert!(!ops.inspects.contains(&(d_hwnd as usize)));
        assert_eq!(
            ops.restores,
            vec![(c_hwnd as usize, native::TopmostRestoreAction::AssertTopmost)]
        );

        // Live draft enables desktop topmost=true: desktop now gets protected & recovers.
        ops.inspects.clear();
        ops.restores.clear();
        let mut draft_on = ctrl.profile.settings.clone();
        draft_on.topmost = true;
        ctrl.handle_ui_action(Action::Draft(draft_on), &mut ui, &mut tray, t);
        ctrl.tick(t, (200, 200), &mut ui).unwrap();
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Restored(TopmostDrift::TopmostFlagLost),
                TopmostCheckOutcome::Healthy,
            )
        );
        assert_eq!(
            ops.restores,
            vec![(d_hwnd as usize, native::TopmostRestoreAction::AssertTopmost)]
        );

        // Commit topmost=true, then live draft opts desktop back out to topmost=false.
        let mut commit_on = ctrl.profile.settings.clone();
        commit_on.topmost = true;
        ctrl.handle_ui_action(Action::Apply(commit_on, true), &mut ui, &mut tray, t);
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        let mut draft_off = ctrl.profile.settings.clone();
        draft_off.topmost = false;
        ctrl.handle_ui_action(Action::Draft(draft_off), &mut ui, &mut tray, t);
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        ops.inspects.clear();
        ops.restores.clear();
        ops.set(
            d_hwnd,
            MockHwndState {
                has_topmost_flag: false,
                ..MockHwndState::healthy()
            },
        );
        ops.set(
            c_hwnd,
            MockHwndState {
                has_topmost_flag: false,
                ..MockHwndState::healthy()
            },
        );
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Skipped,
                TopmostCheckOutcome::Restored(TopmostDrift::TopmostFlagLost),
            )
        );
        assert!(!ops.inspects.contains(&(d_hwnd as usize)));
    }

    #[test]
    fn zorder_hidden_fullscreen_and_external_hide_or_minimize_recovery() {
        let prof = open_both_enabled_profile("zorder-hidden-and-wind", true);
        let displays = test_displays();
        let mon_area = displays[0].area;
        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, displays, (200, 200), t, true).unwrap();
        let mut ui = Ui::new();
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        let d_hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap();
        let c_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap();
        let mut ops = MockTopmostOps::new();
        ops.set(
            d_hwnd,
            MockHwndState {
                visible: false,
                has_topmost_flag: false,
                ..MockHwndState::healthy()
            },
        );
        ops.set(
            c_hwnd,
            MockHwndState {
                visible: false,
                has_topmost_flag: false,
                ..MockHwndState::healthy()
            },
        );

        // Fullscreen hide: both overlays intentionally hidden -> Skipped, zero OS calls.
        ctrl.check_fullscreen(Some(mon_area));
        assert!(ctrl.desktop_hidden_fs);
        assert!(ctrl.cursor_hidden_fs);
        assert!(!ctrl.desktop_sprite.as_ref().unwrap().is_visible());
        assert!(!ctrl.cursor_sprite.as_ref().unwrap().is_visible());

        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (TopmostCheckOutcome::Skipped, TopmostCheckOutcome::Skipped)
        );
        assert!(ops.inspects.is_empty());
        assert!(ops.restores.is_empty());
        assert!(!ctrl.desktop_sprite.as_ref().unwrap().is_visible());
        assert!(!ctrl.cursor_sprite.as_ref().unwrap().is_visible());

        // Fullscreen exit: tick re-shows both sprites; guard resumes protecting them.
        ctrl.check_fullscreen(None);
        t += Duration::from_millis(20);
        ctrl.tick(t, (200, 200), &mut ui).unwrap();
        assert!(ctrl.desktop_sprite.as_ref().unwrap().is_visible());
        assert!(ctrl.cursor_sprite.as_ref().unwrap().is_visible());

        // Simulate Win+D external hide (desktop) & external minimize (cursor) while visible.
        ops.set(
            d_hwnd,
            MockHwndState {
                visible: false,
                iconic: false,
                has_topmost_flag: true,
                ..MockHwndState::healthy()
            },
        );
        ops.set(
            c_hwnd,
            MockHwndState {
                visible: true,
                iconic: true,
                has_topmost_flag: true,
                ..MockHwndState::healthy()
            },
        );
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            ctrl.maintain_zorder_with(t, &mut ops),
            (
                TopmostCheckOutcome::Restored(TopmostDrift::ExternallyHidden),
                TopmostCheckOutcome::Restored(TopmostDrift::Minimized),
            )
        );
        assert_eq!(
            ops.restores,
            vec![
                (
                    d_hwnd as usize,
                    native::TopmostRestoreAction::ShowAndAssertTopmost
                ),
                (
                    c_hwnd as usize,
                    native::TopmostRestoreAction::ShowAndAssertTopmost
                ),
            ]
        );
        assert!(ctrl.force_desktop_redraw);
        assert!(ctrl.force_cursor_redraw);
    }

    #[test]
    fn win32_hidden_layered_window_zorder_and_style_preservation() {
        use windows_sys::Win32::Foundation::RECT;
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowLongPtrW, GetWindowRect, IsIconic, IsWindowVisible,
            SetWindowPos, ShowWindow, GWL_EXSTYLE, HWND_NOTOPMOST, SWP_NOACTIVATE, SWP_NOMOVE,
            SWP_NOSIZE, SW_HIDE, SW_SHOWMINNOACTIVE, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
        };

        let prof = open_both_enabled_profile("win32-hidden-zorder", true);
        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, test_displays(), (200, 200), t, true).unwrap();
        let mut ui = Ui::new();
        ctrl.tick(t, (200, 200), &mut ui).unwrap();

        let sprite = ctrl.cursor_sprite.as_mut().unwrap();
        let hwnd = sprite.hwnd().unwrap();
        let mut rect_before = RECT::default();
        assert_ne!(unsafe { GetWindowRect(hwnd, &mut rect_before) }, 0);

        let expected_styles =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        assert_eq!(
            unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 } & expected_styles,
            expected_styles
        );

        // 1. Strip WS_EX_TOPMOST on our own invisible (alpha=0) window only.
        unsafe {
            SetWindowPos(
                hwnd,
                HWND_NOTOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        assert_eq!(
            unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 } & WS_EX_TOPMOST,
            0
        );
        assert_eq!(
            native::classify_topmost_drift(&unsafe { native::inspect_topmost_win32(hwnd) }),
            TopmostDrift::TopmostFlagLost
        );

        t += crate::render::ZORDER_CHECK_INTERVAL;
        let mut win32_ops = Win32TopmostOps;
        let outcome = sprite.maintain_zorder_with(t, true, &mut win32_ops);
        assert!(matches!(
            outcome,
            TopmostCheckOutcome::Restored(TopmostDrift::TopmostFlagLost)
                | TopmostCheckOutcome::Failed(_)
        ));
        assert_eq!(
            unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 } & expected_styles,
            expected_styles
        );
        let mut rect_after = RECT::default();
        assert_ne!(unsafe { GetWindowRect(hwnd, &mut rect_after) }, 0);
        assert_eq!(
            (
                rect_after.left,
                rect_after.top,
                rect_after.right,
                rect_after.bottom
            ),
            (
                rect_before.left,
                rect_before.top,
                rect_before.right,
                rect_before.bottom
            )
        );
        assert_ne!(unsafe { GetForegroundWindow() }, hwnd);

        // 2. External hide (SW_HIDE) recovers visibility & topmost without activating.
        unsafe {
            ShowWindow(hwnd, SW_HIDE);
        }
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
        assert_eq!(
            native::classify_topmost_drift(&unsafe { native::inspect_topmost_win32(hwnd) }),
            TopmostDrift::ExternallyHidden
        );
        sprite.request_zorder_check(t);
        let _ = sprite.maintain_zorder_with(t, true, &mut win32_ops);
        assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
        assert_ne!(
            unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 } & WS_EX_TOPMOST,
            0
        );
        assert_ne!(unsafe { GetForegroundWindow() }, hwnd);

        // 3. External minimize (SW_SHOWMINNOACTIVE) recovers without activating.
        unsafe {
            ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
        }
        assert_ne!(unsafe { IsIconic(hwnd) }, 0);
        assert_eq!(
            native::classify_topmost_drift(&unsafe { native::inspect_topmost_win32(hwnd) }),
            TopmostDrift::Minimized
        );
        sprite.request_zorder_check(t);
        let _ = sprite.maintain_zorder_with(t, true, &mut win32_ops);
        assert_eq!(unsafe { IsIconic(hwnd) }, 0);
        assert_ne!(unsafe { IsWindowVisible(hwnd) }, 0);
        assert_ne!(unsafe { GetForegroundWindow() }, hwnd);

        // 4. Intentional hide must NEVER be re-shown by maintain_zorder_with.
        sprite.hide();
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
        t += crate::render::ZORDER_CHECK_INTERVAL;
        assert_eq!(
            sprite.maintain_zorder_with(t, true, &mut win32_ops),
            TopmostCheckOutcome::Skipped
        );
        assert_eq!(unsafe { IsWindowVisible(hwnd) }, 0);
    }

    fn make_dpi_display(id: &str, area: Area, work_bottom: i32, dpi: u32, hz: u32) -> Display {
        Display {
            info: Screen {
                id: id.into(),
                label: id.into(),
                left: area.left,
                top: area.top,
                right: area.right,
                bottom: area.bottom,
            },
            area,
            work: Area {
                left: area.left,
                top: area.top,
                right: area.right,
                bottom: work_bottom,
            },
            hz,
            dpi_x: dpi,
            dpi_y: dpi,
        }
    }

    #[test]
    fn dpi_auto_scaling_desktop_and_cursor_crossing_live_changes_and_no_drift() {
        let root = test_dir("dpi-auto-scaling");
        let prof_dir = root.join("profile");
        let anim_gif = make_anim_gif(40, 40, 2, 10); // 1:1 aspect, 100ms per frame

        let displays = vec![
            make_dpi_display(
                r"\\.\DISPLAY1",
                Area {
                    left: 0,
                    top: 0,
                    right: 3840,
                    bottom: 2160,
                },
                2100,
                144,
                144,
            ),
            make_dpi_display(
                r"\\.\DISPLAY2",
                Area {
                    left: -1920,
                    top: 0,
                    right: 0,
                    bottom: 1080,
                },
                1040,
                96,
                60,
            ),
            make_dpi_display(
                r"\\.\DISPLAY3",
                Area {
                    left: 3840,
                    top: 0,
                    right: 5760,
                    bottom: 1080,
                },
                1040,
                192,
                240,
            ),
        ];

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let initial = Settings {
            desktop_enabled: true,
            cursor_enabled: true,
            original_facing: crate::profile::SourceFacing::Left,
            size_px: 270,
            speed_px_per_sec: 60.0,
            mode: crate::profile::WalkMode::Taskbar,
            vertical_offset_px: 38,
            clip_at_taskbar: true,
            custom_left_px: 0,
            custom_right_px: 3837,
            custom_baseline_y_px: 2090,
            screen_id: r"\\.\DISPLAY1".into(),
            click_through: true,
            topmost: true,
            start_with_windows: false,
            cursor_original_facing: crate::profile::SourceFacing::Right,
            cursor_size_px: 124,
            cursor_offset_x_px: -40,
            cursor_offset_y_px: 22,
            cursor_follow_mode: crate::profile::CursorFollowMode::Instant,
            cursor_lag_ms: 80,
            cursor_facing_mode: crate::profile::CursorFacingMode::Fixed,
            cursor_hide_on_fullscreen: true,
            ..Settings::default()
        };
        prof.save(
            initial.clone(),
            Change::Import(root.join("desk.gif"), anim_gif.clone()),
            Change::Import(root.join("cur.gif"), anim_gif),
        )
        .unwrap();

        let mut t = Instant::now();
        let mut ctrl = Controller::new(prof, displays.clone(), (1000, 500), t, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.tick(t, (1000, 500), &mut ui).unwrap();

        // 1. Primary monitor (144 DPI == reference): exact physical sizes & offsets.
        let d_pri = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(d_pri.size, (270, 270));
        assert_eq!(d_pri.visible, 232);
        assert_eq!(d_pri.pos.1, 2100 - 270 + 38);
        assert!(d_pri.flip); // traveling right with SourceFacing::Left
        assert_eq!(ctrl.slots[0].saved.requested, 270);

        let c_pri = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_pri.size, (124, 124));
        assert_eq!(c_pri.pos, (960, 522));
        assert!(!c_pri.flip);
        assert_eq!(ctrl.slots[1].saved.requested, 124);

        // 2. Desktop switched to secondary (96 DPI, negative origin): draft preview + apply keeps settings unscaled.
        let mut draft = ctrl.profile.settings.clone();
        draft.screen_id = r"\\.\DISPLAY2".into();
        ctrl.handle_ui_action(Action::Draft(draft.clone()), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (1000, 500), &mut ui).unwrap();
        let d_draft_sec = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(d_draft_sec.size, (180, 180));
        assert_eq!(d_draft_sec.visible, 155);
        assert_eq!(d_draft_sec.pos.1, 1040 - 180 + 25);
        assert!(d_draft_sec.pos.0 < 0);

        // Existing speed (60 px/s) is preserved without DPI scaling.
        let x_before = ctrl.walker.x();
        t += Duration::from_millis(50);
        ctrl.tick(t, (1000, 500), &mut ui).unwrap();
        let moved = (ctrl.walker.x() - x_before).abs();
        assert!(
            (moved - 3.0).abs() < 0.25,
            "expected unscaled 60px/s -> ~3px in 50ms, got {moved}"
        );

        ctrl.handle_ui_action(Action::Apply(draft, true), &mut ui, &mut tray, t);
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(ctrl.slots[0].saved.requested, 180);
        assert_eq!(ctrl.slots[0].saved.animation.height, 180);

        // Settings never mutated or written back with scaled values.
        let reloaded = Profile::open_in_place(&prof_dir).unwrap();
        assert_eq!(reloaded.settings.size_px, 270);
        assert_eq!(reloaded.settings.vertical_offset_px, 38);
        assert_eq!(reloaded.settings.cursor_size_px, 124);
        assert_eq!(reloaded.settings.cursor_offset_x_px, -40);
        assert_eq!(reloaded.settings.cursor_offset_y_px, 22);

        // 3. Cursor crosses both ways across 144 -> 96 -> 192 -> 144 -> 96 -> 144 without drift or re-decoding.
        t += Duration::from_millis(20);
        ctrl.tick(t, (-500, 300), &mut ui).unwrap();
        let c_sec = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_sec.size, (83, 83));
        assert_eq!(c_sec.pos, (-527, 315));
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(ctrl.slots[1].saved.requested, 83);
        assert_eq!(ctrl.slots[1].saved.animation.height, 83);

        t += Duration::from_millis(20);
        ctrl.tick(t, (4500, 300), &mut ui).unwrap();
        let c_ter = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_ter.size, (165, 165));
        assert_eq!(c_ter.pos, (4447, 329));
        drain_decoders(&mut ctrl, &mut ui);
        assert_eq!(ctrl.slots[1].saved.requested, 165);
        assert_eq!(ctrl.slots[1].saved.animation.height, 165);

        // Warmed cache: repeated crossings must NOT decode again, must NOT drift, and must preserve animation cadence.
        let warmed_gen = ctrl.slots[1].decoder.generation();
        let start_frame = ctrl.cursor_sprite.as_ref().unwrap().frame_index();
        for (pt, expected_h, expected_pos) in [
            ((1000, 500), 124u32, (960, 522)),
            ((-500, 300), 83u32, (-527, 315)),
            ((4500, 300), 165u32, (4447, 329)),
            ((1000, 500), 124u32, (960, 522)),
            ((-500, 300), 83u32, (-527, 315)),
            ((1000, 500), 124u32, (960, 522)),
        ] {
            t += Duration::from_millis(20);
            ctrl.tick(t, pt, &mut ui).unwrap();
            let p = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
            assert_eq!(p.size, (expected_h, expected_h));
            assert_eq!(p.pos, expected_pos);
            assert_eq!(ctrl.slots[1].saved.requested, expected_h);
            assert!(!ctrl.slots[1].decoder.is_waiting());
        }
        assert_eq!(
            ctrl.slots[1].decoder.generation(),
            warmed_gen,
            "repeated crossings across warmed monitors should hit cache without re-decoding"
        );
        // 6 * 20ms = 120ms elapsed (> 100ms frame delay) -> animation advanced rather than resetting on crossing.
        assert_ne!(
            ctrl.cursor_sprite.as_ref().unwrap().frame_index(),
            start_frame,
            "animation frame should advance cleanly across monitor crossings"
        );

        // Moving on same secondary monitor within a single animation frame uses move_to fast path.
        if let Some(due) = ctrl.cursor_sprite.as_ref().unwrap().next_gif_due() {
            t = t.max(due) + Duration::from_millis(1);
        } else {
            t += Duration::from_millis(20);
        }
        ctrl.tick(t, (-500, 300), &mut ui).unwrap();
        ctrl.cursor_sprite.as_mut().unwrap().reset_window_counters();
        for dx in [10, 20, 30] {
            t += Duration::from_millis(17);
            ctrl.tick(t, (-500 + dx, 300), &mut ui).unwrap();
        }
        let (presents, moves) = ctrl.cursor_sprite.as_ref().unwrap().window_counters();
        assert_eq!(presents, 0, "moving on same monitor should not re-present");
        assert_eq!(moves, 3);

        // High refresh (240 Hz on DISPLAY3) and idle grace (>150ms) preserved.
        t += Duration::from_millis(20);
        ctrl.tick(t, (4500, 300), &mut ui).unwrap();
        assert!(!ctrl.follower.is_idle());
        let active_wake = ctrl.cursor_sprite.as_ref().unwrap().next.duration_since(t);
        assert!(
            active_wake <= Duration::from_millis(6),
            "expected ~4.17ms 240Hz active interval, got {active_wake:?}"
        );
        t += Duration::from_millis(200);
        ctrl.tick(t, (4500, 300), &mut ui).unwrap();
        assert!(ctrl.follower.is_idle());

        // 4. overlay_dpi_stale avoids redundant display refreshes on known DPI and catches live DPI changes.
        let desk_hwnd = ctrl.desktop_sprite.as_ref().unwrap().hwnd().unwrap() as usize;
        let cur_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap() as usize;
        assert!(!ctrl.overlay_dpi_stale(desk_hwnd, 96, 96));
        assert!(ctrl.overlay_dpi_stale(desk_hwnd, 120, 120));
        assert!(!ctrl.overlay_dpi_stale(cur_hwnd, 192, 192));
        assert!(ctrl.overlay_dpi_stale(cur_hwnd, 144, 144));

        // Live display DPI change on DISPLAY2 (96 -> 120 DPI) updates both desktop and cursor live.
        t += Duration::from_millis(20);
        ctrl.tick(t, (-500, 300), &mut ui).unwrap();
        let mut updated_displays = displays;
        updated_displays[1].dpi_x = 120;
        updated_displays[1].dpi_y = 120;
        ctrl.refresh_displays(updated_displays, &mut ui);
        drain_decoders(&mut ctrl, &mut ui);
        t += Duration::from_millis(20);
        ctrl.tick(t, (-500, 300), &mut ui).unwrap();

        let d_live = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(d_live.size, (225, 225)); // round(270 * 120 / 144)
        assert_eq!(d_live.visible, 225 - 32); // round(38 * 120 / 144) = 32
        assert_eq!(d_live.pos.1, 1040 - 225 + 32);
        assert_eq!(ctrl.slots[0].saved.requested, 225);

        let c_live = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_live.size, (103, 103)); // round(124 * 120 / 144)
        assert_eq!(c_live.pos, (-500 - 33, 300 + 18)); // round(-40*120/144)=-33, round(22*120/144)=18
        assert_eq!(ctrl.slots[1].saved.requested, 103);

        // Original settings remain completely untouched after live DPI changes.
        assert_eq!(ctrl.profile.settings.size_px, 270);
        assert_eq!(ctrl.profile.settings.vertical_offset_px, 38);
        assert_eq!(ctrl.profile.settings.cursor_size_px, 124);
        assert_eq!(ctrl.profile.settings.cursor_offset_x_px, -40);
        assert_eq!(ctrl.profile.settings.cursor_offset_y_px, 22);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dpi_auto_scaling_smooth_cursor_and_same_dpi_monitors() {
        let root = test_dir("dpi-smooth-and-same");
        let prof_dir = root.join("profile");
        let gif = make_solid_gif(32, 32, [40, 180, 120]);

        // Two monitors with identical non-96 DPI (both 144 DPI) -> 1:1 exact, zero resize decode.
        let same_dpi_displays = vec![
            make_dpi_display(
                r"\\.\DISPLAY1",
                Area {
                    left: 0,
                    top: 0,
                    right: 2560,
                    bottom: 1440,
                },
                1400,
                144,
                144,
            ),
            make_dpi_display(
                r"\\.\DISPLAY2",
                Area {
                    left: 2560,
                    top: 0,
                    right: 5120,
                    bottom: 1440,
                },
                1400,
                144,
                144,
            ),
        ];

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let cfg = Settings {
            desktop_enabled: true,
            cursor_enabled: true,
            size_px: 150,
            vertical_offset_px: -20,
            screen_id: r"\\.\DISPLAY2".into(),
            cursor_size_px: 90,
            cursor_offset_x_px: -30,
            cursor_offset_y_px: 18,
            cursor_follow_mode: crate::profile::CursorFollowMode::Smooth,
            cursor_lag_ms: 40,
            cursor_facing_mode: crate::profile::CursorFacingMode::FlipOnHorizontalMove,
            cursor_original_facing: crate::profile::SourceFacing::Right,
            ..Settings::default()
        };
        prof.save(
            cfg,
            Change::Import(root.join("d.gif"), gif.clone()),
            Change::Import(root.join("c.gif"), gif),
        )
        .unwrap();

        let mut t = Instant::now();
        let mut ctrl =
            Controller::new(prof, same_dpi_displays.clone(), (1000, 500), t, true).unwrap();
        let mut ui = Ui::new();
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.tick(t, (1000, 500), &mut ui).unwrap();

        let d_same = ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(d_same.size, (150, 150));
        assert_eq!(d_same.pos.1, 1400 - 150 - 20);
        let gen_before = ctrl.slots[1].decoder.generation();

        // Cross to second 144 DPI monitor and settle Smooth follower: exact 90px and (-30, 18), zero decode.
        for _ in 0..20 {
            t += Duration::from_millis(20);
            ctrl.tick(t, (3000, 500), &mut ui).unwrap();
        }
        let c_same = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_same.size, (90, 90));
        assert_eq!(c_same.pos, (2970, 518));
        assert!(!c_same.flip); // moved right (+2000px) with SourceFacing::Right
        assert_eq!(ctrl.slots[1].decoder.generation(), gen_before);

        // Now change second monitor to 96 DPI (ratio 2/3): Smooth follower settles to scaled (-20, 12)
        // and moving left flips facing cleanly.
        let mut unequal = same_dpi_displays;
        unequal[1].dpi_x = 96;
        unequal[1].dpi_y = 96;
        ctrl.refresh_displays(unequal, &mut ui);
        drain_decoders(&mut ctrl, &mut ui);
        for _ in 0..25 {
            t += Duration::from_millis(20);
            ctrl.tick(t, (2900, 500), &mut ui).unwrap();
        }
        let c_unequal = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_unequal.size, (60, 60));
        assert_eq!(c_unequal.pos, (2900 - 20, 500 + 12));
        assert!(c_unequal.flip); // moved left (-100px) with SourceFacing::Right

        // Cross back to primary (144 DPI) and settle: returns to exact 90px and (-30, 18).
        for _ in 0..25 {
            t += Duration::from_millis(20);
            ctrl.tick(t, (1000, 500), &mut ui).unwrap();
        }
        let c_back = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        assert_eq!(c_back.size, (90, 90));
        assert_eq!(c_back.pos, (1000 - 30, 500 + 18));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn oversized_scaled_gif_startup_imports_and_both_roles_retain_render_size_without_retries() {
        let root = test_dir("dpi-oversized-fallback");
        let prof_dir = root.join("profile");
        // 20 frames 64x36 (16:9): at 36px -> 184,320 B <= 200 KiB; at 2x 72px (128x72) -> 737,280 B > 200 KiB.
        let make_wide_anim = |c1: [u8; 3], c2: [u8; 3]| {
            let mut out = Vec::new();
            let palette = [c1[0], c1[1], c1[2], c2[0], c2[1], c2[2]];
            let mut enc = gif::Encoder::new(&mut out, 64, 36, &palette).unwrap();
            enc.set_repeat(gif::Repeat::Infinite).unwrap();
            for i in 0..20 {
                let mut frame =
                    gif::Frame::from_indexed_pixels(64, 36, vec![(i % 2) as u8; 64 * 36], None);
                frame.delay = 5;
                enc.write_frame(&frame).unwrap();
            }
            drop(enc);
            out
        };
        let saved_gif = make_wide_anim([20, 120, 220], [220, 120, 20]);
        let pick_gif = make_wide_anim([30, 200, 90], [200, 30, 90]);
        let drop_gif = make_wide_anim([180, 40, 200], [40, 180, 200]);
        let pick_path = root.join("pick.gif");
        let drop_path = root.join("drop.gif");
        fs::write(&pick_path, &pick_gif).unwrap();
        fs::write(&drop_path, &drop_gif).unwrap();

        let displays = vec![
            make_dpi_display(
                r"\\.\DISPLAY1",
                Area {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                },
                1040,
                96,
                60,
            ),
            make_dpi_display(
                r"\\.\DISPLAY2",
                Area {
                    left: 1920,
                    top: 0,
                    right: 5760,
                    bottom: 2160,
                },
                2100,
                192,
                60,
            ),
        ];

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let cfg = Settings {
            desktop_enabled: true,
            cursor_enabled: true,
            size_px: 36,
            cursor_size_px: 36,
            screen_id: r"\\.\DISPLAY2".into(),
            cursor_follow_mode: crate::profile::CursorFollowMode::Instant,
            ..Settings::default()
        };
        prof.save(
            cfg,
            Change::Import(root.join("desk.gif"), saved_gif.clone()),
            Change::Import(root.join("cur.gif"), saved_gif.clone()),
        )
        .unwrap();

        let budget = 200 * 1024;
        let mut t = Instant::now();
        // Start directly on 2x high-DPI secondary (requested 72px > 200 KiB budget for 20 frames).
        let mut ctrl =
            Controller::new_with_cache_budget(prof, displays.clone(), (2500, 500), t, true, budget)
                .unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.tick(t, (2500, 500), &mut ui).unwrap();

        // Both roles keep the user's custom GIF (NOT replaced by default), decoded at safe reference size,
        // while retaining requested render size (128x72) and avoiding repeated retries.
        for role in ROLES {
            let idx = media::index(role);
            assert_eq!(*ctrl.slots[idx].saved.bytes, saved_gif);
            assert_eq!(ctrl.slots[idx].saved.requested, 72);
            assert_eq!(ctrl.slots[idx].saved.animation.height, 36);
            assert!(ctrl.slots[idx].saved.cache_bytes() <= budget);
        }
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap().size,
            (128, 72)
        );
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap().size,
            (128, 72)
        );

        let desk_gen = ctrl.slots[0].decoder.generation();
        let cur_gen = ctrl.slots[1].decoder.generation();
        for _ in 0..5 {
            t += Duration::from_millis(20);
            ctrl.tick(t, (2500, 500), &mut ui).unwrap();
            ctrl.refresh_displays(displays.clone(), &mut ui);
        }
        assert_eq!(ctrl.slots[0].decoder.generation(), desk_gen);
        assert_eq!(ctrl.slots[1].decoder.generation(), cur_gen);

        // Pick + Apply on high-DPI secondary works for both roles and retains render size without retries.
        ctrl.open_settings(&mut ui, t);
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, pick_path.clone(), false),
            &mut ui,
            &mut tray,
            t,
        );
        ctrl.handle_ui_action(
            Action::Select(Role::Cursor, pick_path, false),
            &mut ui,
            &mut tray,
            t,
        );
        drain_decoders(&mut ctrl, &mut ui);
        let apply_cfg = ctrl.draft.clone().unwrap();
        ctrl.handle_ui_action(Action::Apply(apply_cfg, true), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (2500, 500), &mut ui).unwrap();
        for role in ROLES {
            let idx = media::index(role);
            assert_eq!(*ctrl.slots[idx].saved.bytes, pick_gif);
            assert_eq!(ctrl.slots[idx].saved.requested, 72);
            assert_eq!(ctrl.slots[idx].saved.animation.height, 36);
            assert!(!ctrl.slots[idx].decoder.is_waiting());
        }
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap().size,
            (128, 72)
        );
        assert_eq!(
            ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap().size,
            (128, 72)
        );

        // Immediate Drop import on high-DPI secondary succeeds and retains render size without retries.
        ctrl.handle_ui_action(
            Action::Select(Role::Desktop, drop_path, true),
            &mut ui,
            &mut tray,
            t,
        );
        drain_decoders(&mut ctrl, &mut ui);
        t += Duration::from_millis(20);
        ctrl.tick(t, (2500, 500), &mut ui).unwrap();
        assert_eq!(*ctrl.slots[0].saved.bytes, drop_gif);
        assert_eq!(ctrl.slots[0].saved.requested, 72);
        assert_eq!(ctrl.slots[0].saved.animation.height, 36);
        assert!(!ctrl.slots[0].decoder.is_waiting());
        assert_eq!(
            ctrl.desktop_sprite.as_ref().unwrap().pose().unwrap().size,
            (128, 72)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn overlay_dpi_stale_uses_actual_hwnd_monitor_while_scaling_follows_pointer() {
        let root = test_dir("dpi-stale-hwnd-monitor");
        let prof_dir = root.join("profile");
        let gif = make_solid_gif(32, 32, [60, 140, 220]);

        let displays = vec![
            make_dpi_display(
                r"\\.\DISPLAY1",
                Area {
                    left: 0,
                    top: 0,
                    right: 3840,
                    bottom: 2160,
                },
                2100,
                144,
                60,
            ),
            make_dpi_display(
                r"\\.\DISPLAY2",
                Area {
                    left: -1920,
                    top: 0,
                    right: 0,
                    bottom: 1080,
                },
                1040,
                96,
                60,
            ),
        ];

        let mut prof = Profile::open_in_place(&prof_dir).unwrap();
        let cfg = Settings {
            desktop_enabled: true,
            cursor_enabled: true,
            cursor_size_px: 80,
            cursor_offset_x_px: -60,
            cursor_offset_y_px: 0,
            cursor_follow_mode: crate::profile::CursorFollowMode::Instant,
            ..Settings::default()
        };
        prof.save(
            cfg,
            Change::Import(root.join("d.gif"), gif.clone()),
            Change::Import(root.join("c.gif"), gif),
        )
        .unwrap();

        let mut t = Instant::now();
        // Pointer at (10, 300) is on DISPLAY1 (144 DPI), while offset -60 puts cursor HWND at [-50..30]
        // (50px on DISPLAY2 @ 96 DPI, 30px on DISPLAY1 @ 144 DPI).
        let mut ctrl = Controller::new(prof, displays, (10, 300), t, true).unwrap();
        let mut ui = Ui::new();
        let mut tray = None;
        drain_decoders(&mut ctrl, &mut ui);
        ctrl.tick(t, (10, 300), &mut ui).unwrap();

        let c_pose = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        // Scaling still follows pointer monitor (DISPLAY1, 144 DPI -> exact 80px and -60px offset).
        assert_eq!(c_pose.size, (80, 80));
        assert_eq!(c_pose.pos, (-50, 300));

        // Event check compares actual HWND monitor (DISPLAY2 @ 96 DPI), avoiding redundant refresh.
        let cur_hwnd = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap() as usize;
        assert!(!ctrl.overlay_dpi_stale(cur_hwnd, 96, 96));
        assert!(ctrl.overlay_dpi_stale(cur_hwnd, 120, 120));
        assert!(ctrl.overlay_dpi_stale(cur_hwnd, 144, 144));

        // Reverse boundary straddle: pointer on DISPLAY2 (-10, 300 @ 96 DPI) with positive offset +45
        // scaled to +30 -> HWND at [20..73] (entirely on DISPLAY1 @ 144 DPI).
        let mut draft = ctrl.profile.settings.clone();
        draft.cursor_offset_x_px = 45;
        ctrl.handle_ui_action(Action::Apply(draft, true), &mut ui, &mut tray, t);
        t += Duration::from_millis(20);
        ctrl.tick(t, (-10, 300), &mut ui).unwrap();

        let c_pose_rev = ctrl.cursor_sprite.as_ref().unwrap().pose().unwrap();
        // Scaling still follows pointer monitor (DISPLAY2, 96/144 = 2/3 -> 53px size, +30px offset).
        assert_eq!(c_pose_rev.size, (53, 53));
        assert_eq!(c_pose_rev.pos, (20, 300));

        // Actual HWND is on DISPLAY1 (144 DPI), so 144 DPI event is NOT stale while 96/120 IS stale.
        let cur_hwnd_rev = ctrl.cursor_sprite.as_ref().unwrap().hwnd().unwrap() as usize;
        assert!(!ctrl.overlay_dpi_stale(cur_hwnd_rev, 144, 144));
        assert!(ctrl.overlay_dpi_stale(cur_hwnd_rev, 96, 96));
        assert!(ctrl.overlay_dpi_stale(cur_hwnd_rev, 120, 120));

        let _ = fs::remove_dir_all(&root);
    }
}
