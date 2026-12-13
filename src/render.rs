use crate::{
    media::Media,
    native::{classify_topmost_drift, TopmostDrift, TopmostOps, TopmostRestoreAction},
    overlay::LayeredWindow,
    runner::AnimClock,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use windows_sys::Win32::Foundation::HWND;

pub struct Playback {
    media: Arc<Media>,
    clock: AnimClock,
}

impl Playback {
    pub fn new(media: &Arc<Media>, now: Instant) -> Self {
        Self {
            media: media.clone(),
            clock: AnimClock::new(now, &media.animation.frames),
        }
    }

    pub fn step(&mut self, media: &Arc<Media>, now: Instant) -> bool {
        if !Arc::ptr_eq(&self.media, media) {
            if self.media.same_bytes(media)
                && self.media.animation.frames.len() == media.animation.frames.len()
            {
                // Seamless resize: preserve current animation frame index & cadence.
                self.media = media.clone();
                let _ = self.clock.update(now, &media.animation.frames);
                return true;
            }
            *self = Self::new(media, now);
            return true;
        }
        self.clock.update(now, &media.animation.frames)
    }

    pub fn frame(&self) -> &[u8] {
        &self.media.animation.frames[self.clock.index].bgra
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.media.animation.width, self.media.animation.height)
    }

    pub fn frame_index(&self) -> usize {
        self.clock.index
    }

    pub fn due(&self) -> Option<Instant> {
        self.clock.next_due(&self.media.animation.frames)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pose {
    pub pos: (i32, i32),
    pub size: (u32, u32),
    pub visible: u32,
    pub flip: bool,
    pub pass: bool,
    pub top: bool,
}

struct Surface {
    window: LayeredWindow,
    pose: Pose,
}

pub const MAX_RENDER_RETRIES: u32 = 5;
const BASE_RETRY_BACKOFF: Duration = Duration::from_millis(50);
const MAX_RETRY_BACKOFF: Duration = Duration::from_millis(500);

pub const ZORDER_CHECK_INTERVAL: Duration = Duration::from_millis(500);
pub const ZORDER_RETRY_BASE: Duration = Duration::from_secs(1);
pub const ZORDER_COOLDOWN: Duration = Duration::from_secs(30);
pub const MAX_ZORDER_RETRIES: u32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopmostCheckOutcome {
    Skipped,
    Throttled,
    Healthy,
    Restored(TopmostDrift),
    Deferred(TopmostDrift),
    Failed(TopmostDrift),
}

#[derive(Clone, Debug, Default)]
struct TopmostGuard {
    next_check: Option<Instant>,
    retry_not_before: Option<Instant>,
    consecutive_failures: u32,
    suppressed_drift: Option<TopmostDrift>,
}

impl TopmostGuard {
    fn reset(&mut self, now: Instant) {
        self.next_check = Some(now + ZORDER_CHECK_INTERVAL);
        self.retry_not_before = None;
        self.consecutive_failures = 0;
        self.suppressed_drift = None;
    }

    fn clear(&mut self) {
        self.next_check = None;
        self.retry_not_before = None;
        self.consecutive_failures = 0;
        self.suppressed_drift = None;
    }

    fn request_immediate(&mut self, now: Instant) {
        self.next_check = Some(now);
        self.retry_not_before = None;
        self.consecutive_failures = 0;
        self.suppressed_drift = None;
    }

    fn check_and_repair<O: TopmostOps>(
        &mut self,
        now: Instant,
        hwnd: HWND,
        ops: &mut O,
    ) -> TopmostCheckOutcome {
        if self.next_check.is_some_and(|t| now < t) {
            return TopmostCheckOutcome::Throttled;
        }
        self.next_check = Some(now + ZORDER_CHECK_INTERVAL);

        let drift = classify_topmost_drift(&unsafe { ops.inspect(hwnd) });
        if drift == TopmostDrift::Healthy {
            self.consecutive_failures = 0;
            self.retry_not_before = None;
            self.suppressed_drift = None;
            return TopmostCheckOutcome::Healthy;
        }

        if self.suppressed_drift.is_some_and(|prev| prev != drift) {
            self.consecutive_failures = 0;
            self.retry_not_before = None;
            self.suppressed_drift = None;
        }

        if self.retry_not_before.is_some_and(|t| now < t) {
            return TopmostCheckOutcome::Deferred(drift);
        }

        let initial_action = match drift {
            TopmostDrift::Minimized | TopmostDrift::ExternallyHidden => {
                TopmostRestoreAction::ShowAndAssertTopmost
            }
            TopmostDrift::TopmostFlagLost | TopmostDrift::NormalWindowAbove(_) => {
                TopmostRestoreAction::AssertTopmost
            }
            TopmostDrift::Healthy => return TopmostCheckOutcome::Healthy,
        };
        unsafe { ops.restore(hwnd, initial_action) };

        let mut after = classify_topmost_drift(&unsafe { ops.inspect(hwnd) });
        if matches!(after, TopmostDrift::NormalWindowAbove(_)) {
            unsafe { ops.restore(hwnd, TopmostRestoreAction::BounceTopmost) };
            after = classify_topmost_drift(&unsafe { ops.inspect(hwnd) });
        }

        if after == TopmostDrift::Healthy {
            self.consecutive_failures = 0;
            self.retry_not_before = None;
            self.suppressed_drift = None;
            TopmostCheckOutcome::Restored(drift)
        } else {
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            self.suppressed_drift = Some(after);
            let wait = if self.consecutive_failures >= MAX_ZORDER_RETRIES {
                ZORDER_COOLDOWN
            } else {
                let shift = (self.consecutive_failures - 1).min(4);
                ZORDER_RETRY_BASE
                    .saturating_mul(1u32 << shift)
                    .min(ZORDER_COOLDOWN)
            };
            self.retry_not_before = Some(now + wait);
            TopmostCheckOutcome::Failed(after)
        }
    }
}

#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RenderFault {
    None,
    FailCreate,
    FailPresent,
    FailMove,
    FailPresentCount(u32),
    FailMoveCount(u32),
}

pub struct Sprite {
    surface: Option<Surface>,
    animation: Playback,
    scratch: Vec<u8>,
    pub next: Instant,
    last: Instant,
    opacity_zero: bool,
    needs_present: bool,
    consecutive_failures: u32,
    suspended: bool,
    zorder_guard: TopmostGuard,
    #[cfg(test)]
    fault: RenderFault,
    #[cfg(test)]
    draw_attempts: u32,
}

impl Sprite {
    pub fn new(media: &Arc<Media>, now: Instant) -> Self {
        Self::with_mode(media, now, false)
    }

    pub fn new_hidden(media: &Arc<Media>, now: Instant) -> Self {
        Self::with_mode(media, now, true)
    }

    fn with_mode(media: &Arc<Media>, now: Instant, opacity_zero: bool) -> Self {
        Self {
            surface: None,
            animation: Playback::new(media, now),
            scratch: Vec::new(),
            next: now,
            last: now,
            opacity_zero,
            needs_present: true,
            consecutive_failures: 0,
            suspended: false,
            zorder_guard: TopmostGuard::default(),
            #[cfg(test)]
            fault: RenderFault::None,
            #[cfg(test)]
            draw_attempts: 0,
        }
    }

    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn resume_from_failure(&mut self, now: Instant) {
        if self.suspended || self.consecutive_failures > 0 {
            self.consecutive_failures = 0;
            self.suspended = false;
            self.needs_present = true;
            self.next = now;
        }
    }

    #[cfg(test)]
    pub(crate) fn set_fault(&mut self, fault: RenderFault) {
        self.fault = fault;
    }

    #[cfg(test)]
    pub(crate) fn draw_attempts(&self) -> u32 {
        self.draw_attempts
    }

    pub fn delta(&mut self, now: Instant) -> f64 {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        dt.min(0.1)
    }

    pub fn frame_index(&self) -> usize {
        self.animation.frame_index()
    }

    pub fn next_gif_due(&self) -> Option<Instant> {
        self.animation.due()
    }

    pub fn pose(&self) -> Option<Pose> {
        self.surface.as_ref().map(|s| s.pose)
    }

    pub fn hwnd(&self) -> Option<HWND> {
        self.surface.as_ref().map(|s| s.window.hwnd())
    }

    pub fn is_visible(&self) -> bool {
        self.surface.as_ref().is_some_and(|s| s.window.is_visible())
    }

    pub fn hide(&mut self) {
        if let Some(s) = self.surface.as_mut() {
            s.window.hide();
        }
        self.zorder_guard.clear();
    }

    pub fn request_zorder_check(&mut self, now: Instant) {
        self.zorder_guard.request_immediate(now);
    }

    pub fn maintain_zorder_with<O: TopmostOps>(
        &mut self,
        now: Instant,
        effective_top: bool,
        ops: &mut O,
    ) -> TopmostCheckOutcome {
        if self.suspended || !effective_top {
            self.zorder_guard.clear();
            return TopmostCheckOutcome::Skipped;
        }
        let Some(s) = self.surface.as_ref() else {
            self.zorder_guard.clear();
            return TopmostCheckOutcome::Skipped;
        };
        if !s.window.is_visible() {
            self.zorder_guard.clear();
            return TopmostCheckOutcome::Skipped;
        }
        let hwnd = s.window.hwnd();
        let outcome = self.zorder_guard.check_and_repair(now, hwnd, ops);
        if matches!(
            outcome,
            TopmostCheckOutcome::Restored(TopmostDrift::Minimized | TopmostDrift::ExternallyHidden)
        ) {
            self.needs_present = true;
        }
        outcome
    }

    pub fn window_counters(&self) -> (u64, u64) {
        self.surface
            .as_ref()
            .map(|s| (s.window.present_calls(), s.window.move_calls()))
            .unwrap_or((0, 0))
    }

    pub fn reset_window_counters(&mut self) {
        if let Some(s) = self.surface.as_mut() {
            s.window.reset_counters();
        }
    }

    pub fn copy_surface_bgra(&self) -> Option<(u32, u32, Vec<u8>)> {
        self.surface.as_ref().map(|s| s.window.copy_bits())
    }

    pub fn draw(
        &mut self,
        now: Instant,
        media: &Arc<Media>,
        mut p: Pose,
        interval: Duration,
    ) -> Result<(), String> {
        if self.suspended {
            return Err("overlay render suspended after repeated failures".to_string());
        }
        #[cfg(test)]
        {
            self.draw_attempts = self.draw_attempts.saturating_add(1);
        }
        let (x, y) = p.pos;
        let w = p.size.0.max(1);
        let h = p.size.1.max(1);
        let vis = p.visible.clamp(1, h);
        p.size = (w, h);
        p.visible = vis;

        match self.draw_inner(now, media, p, x, y, w, h, vis) {
            Ok(()) => {
                self.consecutive_failures = 0;
                self.suspended = false;
                let step = interval.max(Duration::from_millis(1));
                let deadline = self.next + step;
                self.next = if deadline > now && deadline <= now + step {
                    deadline
                } else {
                    now + step
                };
                if let Some(due) = self.animation.due() {
                    if due > now {
                        self.next = self.next.min(due);
                    }
                }
                Ok(())
            }
            Err(err) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                if self.consecutive_failures >= MAX_RENDER_RETRIES {
                    self.suspended = true;
                    self.surface = None;
                    self.needs_present = true;
                    self.next = now + MAX_RETRY_BACKOFF;
                } else {
                    let shift = (self.consecutive_failures - 1).min(4);
                    let backoff = BASE_RETRY_BACKOFF
                        .saturating_mul(1u32 << shift)
                        .min(MAX_RETRY_BACKOFF);
                    self.next = now + backoff;
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_inner(
        &mut self,
        now: Instant,
        media: &Arc<Media>,
        p: Pose,
        x: i32,
        y: i32,
        w: u32,
        h: u32,
        vis: u32,
    ) -> Result<(), String> {
        let changed = self.animation.step(media, now);
        let created = self
            .surface
            .as_ref()
            .is_none_or(|s| s.pose.size != p.size || s.pose.visible != p.visible);
        if created {
            #[cfg(test)]
            if self.fault == RenderFault::FailCreate {
                return Err("injected create failure".to_string());
            }
            let win = if self.opacity_zero {
                LayeredWindow::new_hidden(w, vis, x, y)?
            } else {
                LayeredWindow::new(w, vis, x, y)?
            };
            win.configure(p.pass, p.top);
            self.surface = Some(Surface {
                window: win,
                pose: p,
            });
            self.needs_present = true;
            self.zorder_guard.reset(now);
        }
        let s = self.surface.as_mut().unwrap();
        if (s.pose.pass, s.pose.top) != (p.pass, p.top) {
            s.window.configure(p.pass, p.top);
            if s.pose.top != p.top {
                if p.top {
                    self.zorder_guard.reset(now);
                } else {
                    self.zorder_guard.clear();
                }
            }
        }
        if changed || self.needs_present || s.pose.flip != p.flip {
            self.needs_present = true;
            #[cfg(test)]
            match self.fault {
                RenderFault::FailPresent => return Err("injected present failure".to_string()),
                RenderFault::FailPresentCount(n) if n > 0 => {
                    self.fault = if n == 1 {
                        RenderFault::None
                    } else {
                        RenderFault::FailPresentCount(n - 1)
                    };
                    return Err("injected transient present failure".to_string());
                }
                _ => {}
            }
            let anim = &media.animation;
            let source = self.animation.frame();
            // Exact dimensions use the original pre-scaled cache directly. Clipping
            // is a top-down DIB prefix, never a stretch of the whole animal.
            let bytes = if (anim.width, anim.height) == (w, h) {
                &source[..(w * vis * 4) as usize]
            } else {
                // A narrow lane or a slider drag can temporarily resize the cached GIF.
                self.scratch.resize((w * vis * 4) as usize, 0);
                for row in 0..vis {
                    let iy = (row * anim.height / h).min(anim.height - 1);
                    for col in 0..w {
                        let ix = (col * anim.width / w).min(anim.width - 1);
                        let offset = 4 * (row * w + col) as usize;
                        let i = 4 * (iy * anim.width + ix) as usize;
                        self.scratch[offset..offset + 4].copy_from_slice(&source[i..i + 4]);
                    }
                }
                &self.scratch
            };
            s.window.present(bytes, p.flip, x, y)?;
            self.needs_present = false;
            if created || !s.window.is_visible() {
                s.window.show_no_activate();
                if p.top {
                    s.window.assert_topmost();
                    self.zorder_guard.reset(now);
                }
            }
        } else {
            #[cfg(test)]
            match self.fault {
                RenderFault::FailMove => return Err("injected move failure".to_string()),
                RenderFault::FailMoveCount(n) if n > 0 => {
                    self.fault = if n == 1 {
                        RenderFault::None
                    } else {
                        RenderFault::FailMoveCount(n - 1)
                    };
                    return Err("injected transient move failure".to_string());
                }
                _ => {}
            }
            s.window.move_to(x, y)?;
            if !s.window.is_visible() {
                s.window.show_no_activate();
                if p.top {
                    s.window.assert_topmost();
                    self.zorder_guard.reset(now);
                }
            }
        }
        s.pose = p;
        Ok(())
    }
}
