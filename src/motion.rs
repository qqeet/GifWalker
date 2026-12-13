use crate::bridge::Screen;
use crate::profile::{CursorFacingMode, CursorFollowMode, Settings, SourceFacing, WalkMode};
use std::time::{Duration, Instant};

pub const DEFAULT_REFRESH_HZ: u32 = 60;
pub const MIN_REFRESH_HZ: u32 = 24;
pub const MAX_REFRESH_HZ: u32 = 1000;
pub const CURSOR_MAX_WIDTH_PX: u32 = 1024;
pub const CURSOR_STATIONARY_GRACE_SECS: f64 = 0.15;
pub const CURSOR_IDLE_MAX_INTERVAL_MS: f64 = 1000.0 / 30.0;
pub const CURSOR_FLIP_JITTER_PX: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Area {
    pub fn width(self) -> i32 {
        (self.right - self.left).max(0)
    }

    pub fn height(self) -> i32 {
        (self.bottom - self.top).max(0)
    }

    pub fn contains(&self, (x, y): (i32, i32)) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn covered_by(&self, other: Self) -> bool {
        other.right > other.left
            && other.bottom > other.top
            && other.left <= self.left + 2
            && other.top <= self.top + 2
            && other.right >= self.right - 2
            && other.bottom >= self.bottom - 2
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Display {
    pub info: Screen,
    pub area: Area,
    pub work: Area,
    pub hz: u32,
    pub dpi_x: u32,
    pub dpi_y: u32,
}

impl Display {
    pub fn scale_x(&self) -> f64 {
        if self.dpi_x > 0 {
            f64::from(self.dpi_x) / 96.0
        } else {
            1.0
        }
    }

    pub fn scale_y(&self) -> f64 {
        if self.dpi_y > 0 {
            f64::from(self.dpi_y) / 96.0
        } else {
            1.0
        }
    }
}

pub fn normalize_refresh_hz(hz: i32) -> u32 {
    if (MIN_REFRESH_HZ as i32..=MAX_REFRESH_HZ as i32).contains(&hz) {
        hz as u32
    } else {
        DEFAULT_REFRESH_HZ
    }
}

pub fn selected<'a>(displays: &'a [Display], s: &Settings) -> &'a Display {
    displays
        .iter()
        .find(|d| d.info.id.eq_ignore_ascii_case(&s.screen_id))
        .unwrap_or(&displays[0])
}

pub fn under(displays: &[Display], point: (i32, i32)) -> &Display {
    displays
        .iter()
        .find(|d| d.area.contains(point))
        .unwrap_or(&displays[0])
}

pub fn clamp_picked_range(
    start_x: i32,
    end_x: i32,
    baseline_y: i32,
    displays: &[Display],
) -> (i32, i32, i32, &Display) {
    let mon = under(displays, (start_x, baseline_y));
    let r = mon.area;
    let cs = start_x.clamp(r.left, r.right);
    let ce = end_x.clamp(r.left, r.right);
    let left = cs.min(ce);
    let right = cs.max(ce);
    let baseline = baseline_y.clamp(r.top, r.bottom);
    (left, right, baseline, mon)
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub left: i32,
    pub right: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub visible: u32,
}

pub fn fit(aspect: f64, height: u32, limit: u32) -> (u32, u32) {
    let safe_aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        1.0
    };
    let cap_h = height.max(1);
    let cap_w = limit.max(1);
    let target_w = f64::from(cap_h) * safe_aspect;
    if !target_w.is_finite() {
        return (cap_w, 1);
    }
    if target_w > f64::from(cap_w) {
        let h = (f64::from(cap_w) / safe_aspect)
            .round()
            .clamp(1.0, f64::from(cap_h)) as u32;
        (cap_w, h)
    } else {
        let w = target_w.round().clamp(1.0, f64::from(cap_w)) as u32;
        (w, cap_h)
    }
}

pub fn min_visible_height_px(full_height_px: i32) -> i32 {
    let safe = full_height_px.max(1);
    let floor_min = safe.min(12);
    let quarter = (safe + 3) / 4;
    quarter.clamp(floor_min, safe)
}

pub fn desktop(d: &Display, s: &Settings, aspect: f64) -> Layout {
    let a = d.area;
    let w = d.work;
    let (left, right, floor, taskbar_mode) = if s.mode == WalkMode::Taskbar {
        (w.left, w.right.max(w.left + 1), w.bottom, true)
    } else {
        let raw_l = s.custom_left_px.min(s.custom_right_px);
        let raw_r = s.custom_left_px.max(s.custom_right_px);
        let overlap_l = raw_l.max(a.left);
        let overlap_r = raw_r.min(a.right);
        let overlap_w = overlap_r - overlap_l;
        let min_req = 24.min((raw_r.saturating_sub(raw_l)).max(2));
        if overlap_w < min_req {
            let margin = 40.min((w.width() / 10).max(0));
            let sl = w.left + margin;
            let sr = (w.right - margin).max(sl + 2);
            (sl, sr, w.bottom, false)
        } else {
            let max_l = (a.right - 2).max(a.left);
            let l = raw_l.clamp(a.left, max_l);
            let min_r = (l + 2).min(a.right);
            let r = raw_r.clamp(min_r, a.right);
            let min_y = a.bottom.min(a.top + 24.min((a.height() / 4).max(1)));
            let y = s.custom_baseline_y_px;
            let baseline = if y < a.top || y > a.bottom {
                w.bottom
            } else {
                y.clamp(min_y, a.bottom)
            };
            (l, r, baseline, false)
        }
    };
    let range_w = (right - left).max(1);
    let limit = if range_w > 1 {
        ((range_w * 3) / 4).max(1) as u32
    } else {
        1
    };
    let max_h = (floor - a.top).max(1);
    let target_h = s.size_px.clamp(24, 320).min(max_h).max(1) as u32;
    let (width, height) = fit(aspect, target_h, limit);
    let h = height as i32;
    let base = floor - h;
    let (y, visible) = if !taskbar_mode {
        (base, h)
    } else if s.clip_at_taskbar {
        let min_visible = min_visible_height_px(h);
        let clip_bottom = w.bottom;
        let min_top = (a.top.max(w.top)).min(a.top.max(clip_bottom - min_visible));
        let max_top = min_top.max(clip_bottom - min_visible);
        let clamped_top = (base + s.vertical_offset_px).clamp(min_top, max_top);
        let clipped_bottom = (clamped_top + h).min(clip_bottom);
        (clamped_top, (clipped_bottom - clamped_top).clamp(1, h))
    } else {
        let min_top = a.top;
        let max_top = min_top.max(a.bottom - h);
        let clamped_top = (base + s.vertical_offset_px).clamp(min_top, max_top);
        let visible_bottom = (clamped_top + h).min(a.bottom);
        (clamped_top, (visible_bottom - clamped_top).clamp(1, h))
    };
    Layout {
        left,
        right,
        y,
        width,
        height,
        visible: visible as u32,
    }
}

pub fn should_mirror_horizontal(travel_right: bool, original_facing: SourceFacing) -> bool {
    travel_right != (original_facing == SourceFacing::Right)
}

pub struct Walker {
    x: f64,
    right: bool,
    initialized: bool,
    pub bounces: u64,
}

impl Default for Walker {
    fn default() -> Self {
        Self {
            x: 0.0,
            right: true,
            initialized: false,
            bounces: 0,
        }
    }
}

impl Walker {
    pub fn x(&self) -> f64 {
        self.x
    }

    pub fn facing_right(&self) -> bool {
        self.right
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn set_x(&mut self, x: f64, l: Layout) {
        let a = f64::from(l.left);
        let b = f64::from((l.right - l.width as i32).max(l.left));
        self.x = x.clamp(a, b);
        self.initialized = true;
    }

    pub fn reset(&mut self, l: Layout, facing_right: bool) {
        let a = f64::from(l.left);
        let b = f64::from((l.right - l.width as i32).max(l.left));
        self.x = (a + (b - a) * 0.25).clamp(a, b);
        self.right = facing_right;
        self.bounces = 0;
        self.initialized = true;
    }

    pub fn clamp_to(&mut self, l: Layout) {
        let a = f64::from(l.left);
        let b = f64::from((l.right - l.width as i32).max(l.left));
        if !self.initialized {
            self.reset(l, true);
        } else {
            self.x = self.x.clamp(a, b);
        }
    }

    pub fn step(&mut self, l: Layout, s: &Settings, dt: f64, paused: bool) -> (i32, bool) {
        let a = f64::from(l.left);
        let b = f64::from((l.right - l.width as i32).max(l.left));
        if !self.initialized {
            self.reset(l, true);
        }
        if paused {
            self.x = self.x.clamp(a, b);
        } else if b > a {
            let dir = if self.right { 1.0 } else { -1.0 };
            self.x += dt.clamp(0.0, 0.1) * s.speed_px_per_sec * dir;
            if self.x >= b {
                self.x = b;
                if self.right {
                    self.right = false;
                    self.bounces += 1;
                }
            } else if self.x <= a {
                self.x = a;
                if !self.right {
                    self.right = true;
                    self.bounces += 1;
                }
            }
        } else {
            self.x = a;
        }
        let flip = should_mirror_horizontal(self.right, s.original_facing);
        (self.x.round() as i32, flip)
    }
}

pub struct Follower {
    x: f64,
    y: f64,
    anchor: i32,
    right: bool,
    last: (i32, i32),
    since: Instant,
    idle: bool,
}

impl Follower {
    pub fn new(p: (i32, i32), s: &Settings, now: Instant) -> Self {
        Self {
            x: f64::from(p.0 + s.cursor_offset_x_px),
            y: f64::from(p.1 + s.cursor_offset_y_px),
            anchor: p.0,
            right: s.cursor_original_facing == SourceFacing::Right,
            last: p,
            since: now,
            idle: false,
        }
    }

    pub fn position(&self) -> (f64, f64) {
        (self.x, self.y)
    }

    pub fn is_idle(&self) -> bool {
        self.idle
    }

    pub fn is_settled(&self, p: (i32, i32), s: &Settings) -> bool {
        let tx = f64::from(p.0 + s.cursor_offset_x_px);
        let ty = f64::from(p.1 + s.cursor_offset_y_px);
        (tx - self.x).abs() < 1e-6 && (ty - self.y).abs() < 1e-6
    }

    pub fn reset(&mut self, p: (i32, i32), s: &Settings, now: Instant) {
        self.x = f64::from(p.0 + s.cursor_offset_x_px);
        self.y = f64::from(p.1 + s.cursor_offset_y_px);
        self.anchor = p.0;
        self.right = s.cursor_original_facing == SourceFacing::Right;
        self.last = p;
        self.since = now;
        self.idle = false;
    }

    pub fn step(
        &mut self,
        p: (i32, i32),
        s: &Settings,
        dt: f64,
        now: Instant,
        hz: u32,
    ) -> ((i32, i32), bool, Duration) {
        self.step_with_gif_due(p, s, dt, now, hz, None)
    }

    pub fn step_with_gif_due(
        &mut self,
        p: (i32, i32),
        s: &Settings,
        dt: f64,
        now: Instant,
        hz: u32,
        next_gif_due: Option<Instant>,
    ) -> ((i32, i32), bool, Duration) {
        let tx = f64::from(p.0 + s.cursor_offset_x_px);
        let ty = f64::from(p.1 + s.cursor_offset_y_px);
        let dt_clamped = dt.clamp(0.0, 0.1);
        if s.cursor_follow_mode == CursorFollowMode::Smooth {
            let tau = (f64::from(s.cursor_lag_ms.max(5)) / 1000.0).max(0.005);
            let alpha = 1.0 - (-dt_clamped / tau).exp();
            self.x += (tx - self.x) * alpha;
            self.y += (ty - self.y) * alpha;
            if (self.x - tx).abs() < 0.25 {
                self.x = tx;
            }
            if (self.y - ty).abs() < 0.25 {
                self.y = ty;
            }
        } else {
            self.x = tx;
            self.y = ty;
        }

        let flip = if s.cursor_facing_mode == CursorFacingMode::Fixed {
            self.anchor = p.0;
            false
        } else {
            let dx = p.0 - self.anchor;
            if self.right {
                if dx > 0 {
                    self.anchor = p.0;
                } else if dx <= -CURSOR_FLIP_JITTER_PX {
                    self.right = false;
                    self.anchor = p.0;
                }
            } else if dx < 0 {
                self.anchor = p.0;
            } else if dx >= CURSOR_FLIP_JITTER_PX {
                self.right = true;
                self.anchor = p.0;
            }
            should_mirror_horizontal(self.right, s.cursor_original_facing)
        };

        let moved = self.last != p;
        let settled = (tx - self.x).abs() < 1e-6 && (ty - self.y).abs() < 1e-6;
        self.last = p;
        if moved || !settled {
            self.since = now;
        }

        let rate = normalize_refresh_hz(hz as i32);
        let active = Duration::from_secs_f64(1.0 / f64::from(rate));
        let interval = if now.saturating_duration_since(self.since)
            >= Duration::from_secs_f64(CURSOR_STATIONARY_GRACE_SECS)
        {
            self.idle = true;
            let idle_max = active.max(Duration::from_secs_f64(
                CURSOR_IDLE_MAX_INTERVAL_MS / 1000.0,
            ));
            if let Some(due) = next_gif_due {
                if due > now {
                    (due - now).clamp(active, idle_max)
                } else {
                    active
                }
            } else {
                idle_max
            }
        } else {
            self.idle = false;
            active
        };

        (
            (self.x.round() as i32, self.y.round() as i32),
            flip,
            interval,
        )
    }
}

/// Deterministic delta-seconds pacing policy for cursor tracking.
pub struct DeterministicPacer {
    has_last: bool,
    last_pos: (i32, i32),
    stationary_secs: f64,
    pub active_hz: u32,
    pub current_interval_ms: f64,
    pub is_idle: bool,
}

impl Default for DeterministicPacer {
    fn default() -> Self {
        Self {
            has_last: false,
            last_pos: (0, 0),
            stationary_secs: 0.0,
            active_hz: DEFAULT_REFRESH_HZ,
            current_interval_ms: 1000.0 / f64::from(DEFAULT_REFRESH_HZ),
            is_idle: false,
        }
    }
}

impl DeterministicPacer {
    pub fn reset(&mut self, x: i32, y: i32, monitor_hz: i32) {
        self.has_last = true;
        self.last_pos = (x, y);
        self.stationary_secs = 0.0;
        self.is_idle = false;
        self.active_hz = normalize_refresh_hz(monitor_hz);
        self.current_interval_ms = 1000.0 / f64::from(self.active_hz);
    }

    pub fn compute_next_interval_ms(
        &mut self,
        delta_secs: f64,
        x: i32,
        y: i32,
        monitor_hz: i32,
        is_settled: bool,
        time_until_next_gif_ms: f64,
    ) -> f64 {
        let hz = normalize_refresh_hz(monitor_hz);
        self.active_hz = hz;
        let active_ms = 1000.0 / f64::from(hz);

        let moved = !self.has_last || self.last_pos != (x, y);
        self.last_pos = (x, y);
        self.has_last = true;

        if moved || !is_settled {
            self.stationary_secs = 0.0;
            self.is_idle = false;
            self.current_interval_ms = active_ms;
            return active_ms;
        }

        self.stationary_secs += delta_secs.max(0.0);
        if self.stationary_secs < CURSOR_STATIONARY_GRACE_SECS {
            self.is_idle = false;
            self.current_interval_ms = active_ms;
            return active_ms;
        }

        self.is_idle = true;
        let mut idle_ms = active_ms.max(CURSOR_IDLE_MAX_INTERVAL_MS);
        if time_until_next_gif_ms.is_finite() && time_until_next_gif_ms > 0.0 {
            idle_ms = time_until_next_gif_ms.clamp(active_ms, idle_ms);
        }
        self.current_interval_ms = idle_ms;
        idle_ms
    }
}
