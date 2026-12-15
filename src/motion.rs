use crate::bridge::Screen;
use crate::profile::{CursorFacingMode, CursorFollowMode, Settings, SourceFacing, WalkMode};
use std::time::{Duration, Instant};

pub const DEFAULT_REFRESH_HZ: u32 = 60;
pub const MIN_REFRESH_HZ: u32 = 24;
pub const MAX_REFRESH_HZ: u32 = 1000;
pub const DEFAULT_DPI: u32 = 96;
pub const MIN_EFFECTIVE_DPI: u32 = 48;
pub const MAX_EFFECTIVE_DPI: u32 = 960;
pub const CURSOR_MAX_WIDTH_PX: u32 = 1024;
pub const MAX_SCALED_DESKTOP_HEIGHT_PX: u32 = 2048;
pub const MAX_SCALED_CURSOR_HEIGHT_PX: u32 = CURSOR_MAX_WIDTH_PX;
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

    pub fn intersection_area(self, other: Self) -> u64 {
        let w = (i64::from(self.right.min(other.right)) - i64::from(self.left.max(other.left)))
            .max(0) as u64;
        let h = (i64::from(self.bottom.min(other.bottom)) - i64::from(self.top.max(other.top)))
            .max(0) as u64;
        w.saturating_mul(h)
    }

    pub fn distance_sq_to(self, other: Self) -> u128 {
        let dx = if self.right < other.left {
            (i64::from(other.left) - i64::from(self.right)) as u128
        } else if other.right < self.left {
            (i64::from(self.left) - i64::from(other.right)) as u128
        } else {
            0
        };
        let dy = if self.bottom < other.top {
            (i64::from(other.top) - i64::from(self.bottom)) as u128
        } else if other.bottom < self.top {
            (i64::from(self.top) - i64::from(other.bottom)) as u128
        } else {
            0
        };
        dx * dx + dy * dy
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
    pub fn effective_dpi_x(&self) -> u32 {
        normalize_dpi(self.dpi_x)
    }

    pub fn effective_dpi_y(&self) -> u32 {
        normalize_dpi(self.dpi_y)
    }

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

pub fn normalize_dpi(dpi: u32) -> u32 {
    if dpi == 0 {
        DEFAULT_DPI
    } else {
        dpi.clamp(MIN_EFFECTIVE_DPI, MAX_EFFECTIVE_DPI)
    }
}

pub fn normalize_refresh_hz(hz: i32) -> u32 {
    if (MIN_REFRESH_HZ as i32..=MAX_REFRESH_HZ as i32).contains(&hz) {
        hz as u32
    } else {
        DEFAULT_REFRESH_HZ
    }
}

pub fn primary(displays: &[Display]) -> &Display {
    &displays[0]
}

pub fn scale_offset_px(offset_px: i32, target_dpi: u32, reference_dpi: u32) -> i32 {
    let target = normalize_dpi(target_dpi);
    let reference = normalize_dpi(reference_dpi);
    if target == reference || offset_px == 0 {
        return offset_px;
    }
    let scaled = (f64::from(offset_px) * f64::from(target) / f64::from(reference)).round();
    if !scaled.is_finite() {
        return offset_px;
    }
    scaled.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

pub fn scale_size_px(
    size_px: u32,
    target_dpi: u32,
    reference_dpi: u32,
    min_px: u32,
    max_px: u32,
) -> u32 {
    let lo = min_px.max(1);
    let hi = max_px.max(lo);
    let target = normalize_dpi(target_dpi);
    let reference = normalize_dpi(reference_dpi);
    if target == reference {
        return size_px.clamp(lo, hi);
    }
    let scaled = (f64::from(size_px) * f64::from(target) / f64::from(reference)).round();
    if !scaled.is_finite() {
        return size_px.clamp(lo, hi);
    }
    scaled.clamp(f64::from(lo), f64::from(hi)) as u32
}

pub fn scaled_desktop_height_px(s: &Settings, target: &Display, primary: &Display) -> u32 {
    let base = s.size_px.clamp(24, 320) as u32;
    scale_size_px(
        base,
        target.effective_dpi_y(),
        primary.effective_dpi_y(),
        1,
        MAX_SCALED_DESKTOP_HEIGHT_PX,
    )
}

pub fn scaled_desktop_vertical_offset_px(s: &Settings, target: &Display, primary: &Display) -> i32 {
    scale_offset_px(
        s.vertical_offset_px,
        target.effective_dpi_y(),
        primary.effective_dpi_y(),
    )
}

pub fn scaled_cursor_height_px(s: &Settings, target: &Display, primary: &Display) -> u32 {
    let base = s.cursor_size_px.clamp(16, 256) as u32;
    scale_size_px(
        base,
        target.effective_dpi_y(),
        primary.effective_dpi_y(),
        1,
        MAX_SCALED_CURSOR_HEIGHT_PX,
    )
}

pub fn scaled_cursor_offset_px(s: &Settings, target: &Display, primary: &Display) -> (i32, i32) {
    (
        scale_offset_px(
            s.cursor_offset_x_px,
            target.effective_dpi_x(),
            primary.effective_dpi_x(),
        ),
        scale_offset_px(
            s.cursor_offset_y_px,
            target.effective_dpi_y(),
            primary.effective_dpi_y(),
        ),
    )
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

pub fn under_rect(displays: &[Display], rect: Area) -> &Display {
    let mut best = &displays[0];
    let mut best_overlap = rect.intersection_area(best.area);
    for d in &displays[1..] {
        let overlap = rect.intersection_area(d.area);
        if overlap > best_overlap {
            best_overlap = overlap;
            best = d;
        }
    }
    if best_overlap > 0 {
        return best;
    }
    let mut nearest = &displays[0];
    let mut best_dist = rect.distance_sq_to(nearest.area);
    for d in &displays[1..] {
        let dist = rect.distance_sq_to(d.area);
        if dist < best_dist {
            best_dist = dist;
            nearest = d;
        }
    }
    nearest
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
    desktop_for_display(d, d, s, aspect)
}

pub fn desktop_for_display(d: &Display, primary: &Display, s: &Settings, aspect: f64) -> Layout {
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
    let max_h = (floor - a.top).max(1) as u32;
    let target_h = scaled_desktop_height_px(s, d, primary).min(max_h).max(1);
    let (width, height) = fit(aspect, target_h, limit);
    let h = height as i32;
    let base = floor - h;
    let vertical_offset = scaled_desktop_vertical_offset_px(s, d, primary);
    let (y, visible) = if !taskbar_mode {
        (base, h)
    } else if s.clip_at_taskbar {
        let min_visible = min_visible_height_px(h);
        let clip_bottom = w.bottom;
        let min_top = (a.top.max(w.top)).min(a.top.max(clip_bottom - min_visible));
        let max_top = min_top.max(clip_bottom - min_visible);
        let clamped_top = base.saturating_add(vertical_offset).clamp(min_top, max_top);
        let clipped_bottom = (clamped_top + h).min(clip_bottom);
        (clamped_top, (clipped_bottom - clamped_top).clamp(1, h))
    } else {
        let min_top = a.top;
        let max_top = min_top.max(a.bottom - h);
        let clamped_top = base.saturating_add(vertical_offset).clamp(min_top, max_top);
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
        Self::new_with_offset(p, (s.cursor_offset_x_px, s.cursor_offset_y_px), s, now)
    }

    pub fn new_with_offset(p: (i32, i32), offset: (i32, i32), s: &Settings, now: Instant) -> Self {
        Self {
            x: f64::from(p.0.saturating_add(offset.0)),
            y: f64::from(p.1.saturating_add(offset.1)),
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
        self.is_settled_with_offset(p, (s.cursor_offset_x_px, s.cursor_offset_y_px))
    }

    pub fn is_settled_with_offset(&self, p: (i32, i32), offset: (i32, i32)) -> bool {
        let tx = f64::from(p.0.saturating_add(offset.0));
        let ty = f64::from(p.1.saturating_add(offset.1));
        (tx - self.x).abs() < 1e-6 && (ty - self.y).abs() < 1e-6
    }

    pub fn reset(&mut self, p: (i32, i32), s: &Settings, now: Instant) {
        self.reset_with_offset(p, (s.cursor_offset_x_px, s.cursor_offset_y_px), s, now);
    }

    pub fn reset_with_offset(
        &mut self,
        p: (i32, i32),
        offset: (i32, i32),
        s: &Settings,
        now: Instant,
    ) {
        self.x = f64::from(p.0.saturating_add(offset.0));
        self.y = f64::from(p.1.saturating_add(offset.1));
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
        self.step_with_offset_and_gif_due(
            p,
            (s.cursor_offset_x_px, s.cursor_offset_y_px),
            s,
            dt,
            now,
            hz,
            next_gif_due,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn step_with_offset_and_gif_due(
        &mut self,
        p: (i32, i32),
        offset: (i32, i32),
        s: &Settings,
        dt: f64,
        now: Instant,
        hz: u32,
        next_gif_due: Option<Instant>,
    ) -> ((i32, i32), bool, Duration) {
        let tx = f64::from(p.0.saturating_add(offset.0));
        let ty = f64::from(p.1.saturating_add(offset.1));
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

#[cfg(test)]
mod tests {
    use super::*;

    fn make_display(id: &str, area: Area, work: Area, hz: u32, dpi_x: u32, dpi_y: u32) -> Display {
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
            work,
            hz,
            dpi_x,
            dpi_y,
        }
    }

    #[test]
    fn dpi_scaling_same_unequal_signed_limits_and_fallback() {
        let primary_144 = make_display(
            r"\\.\DISPLAY1",
            Area {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2160,
            },
            Area {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2100,
            },
            144,
            144,
            144,
        );
        let secondary_96 = make_display(
            r"\\.\DISPLAY2",
            Area {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            Area {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1040,
            },
            60,
            96,
            96,
        );
        let secondary_192 = make_display(
            r"\\.\DISPLAY3",
            Area {
                left: 3840,
                top: 0,
                right: 5760,
                bottom: 1080,
            },
            Area {
                left: 3840,
                top: 0,
                right: 5760,
                bottom: 1040,
            },
            240,
            192,
            192,
        );
        let s = Settings {
            size_px: 270,
            vertical_offset_px: 38,
            cursor_size_px: 124,
            cursor_offset_x_px: -40,
            cursor_offset_y_px: 22,
            ..Settings::default()
        };

        // Same DPI (primary as reference): exact preservation.
        assert_eq!(
            scaled_desktop_height_px(&s, &primary_144, &primary_144),
            270
        );
        assert_eq!(
            scaled_desktop_vertical_offset_px(&s, &primary_144, &primary_144),
            38
        );
        assert_eq!(scaled_cursor_height_px(&s, &primary_144, &primary_144), 124);
        assert_eq!(
            scaled_cursor_offset_px(&s, &primary_144, &primary_144),
            (-40, 22)
        );

        // Downscale 144 -> 96 (ratio 2/3): signed offsets and sizes scale accurately.
        assert_eq!(
            scaled_desktop_height_px(&s, &secondary_96, &primary_144),
            180
        );
        assert_eq!(
            scaled_desktop_vertical_offset_px(&s, &secondary_96, &primary_144),
            25
        );
        assert_eq!(scaled_cursor_height_px(&s, &secondary_96, &primary_144), 83);
        assert_eq!(
            scaled_cursor_offset_px(&s, &secondary_96, &primary_144),
            (-27, 15)
        );

        // Upscale 96 -> 192 (ratio 2.0): exceeds base 320/256 caps safely up to scaled max limits.
        assert_eq!(
            scaled_desktop_height_px(&s, &secondary_192, &secondary_96),
            540
        );
        assert_eq!(
            scaled_desktop_vertical_offset_px(&s, &secondary_192, &secondary_96),
            76
        );
        assert_eq!(
            scaled_cursor_height_px(&s, &secondary_192, &secondary_96),
            248
        );
        assert_eq!(
            scaled_cursor_offset_px(&s, &secondary_192, &secondary_96),
            (-80, 44)
        );

        // Symmetric negative vertical offset & zero offset.
        assert_eq!(scale_offset_px(-38, 96, 144), -25);
        assert_eq!(scale_offset_px(0, 192, 96), 0);

        // Fallback & safe bounds for invalid or extreme DPI values.
        assert_eq!(normalize_dpi(0), DEFAULT_DPI);
        assert_eq!(normalize_dpi(1), MIN_EFFECTIVE_DPI);
        assert_eq!(normalize_dpi(100_000), MAX_EFFECTIVE_DPI);
        let huge_dpi = make_display(
            r"\\.\DISPLAY_EXTREME",
            secondary_192.area,
            secondary_192.work,
            60,
            100_000,
            100_000,
        );
        let zero_dpi = make_display(
            r"\\.\DISPLAY_ZERO",
            secondary_96.area,
            secondary_96.work,
            60,
            0,
            0,
        );
        let max_s = Settings {
            size_px: 320,
            cursor_size_px: 256,
            ..Settings::default()
        };
        assert_eq!(
            scaled_desktop_height_px(&max_s, &huge_dpi, &zero_dpi),
            MAX_SCALED_DESKTOP_HEIGHT_PX
        );
        assert_eq!(
            scaled_cursor_height_px(&max_s, &huge_dpi, &zero_dpi),
            MAX_SCALED_CURSOR_HEIGHT_PX
        );
        assert_eq!(scaled_desktop_height_px(&s, &zero_dpi, &primary_144), 180);
    }

    #[test]
    fn desktop_layout_dpi_respects_taskbar_clipping_negative_origin_and_custom_segment() {
        let primary = make_display(
            r"\\.\DISPLAY1",
            Area {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2160,
            },
            Area {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2100,
            },
            144,
            144,
            144,
        );
        let secondary = make_display(
            r"\\.\DISPLAY2",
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
            60,
            96,
            96,
        );

        let mut s = Settings {
            size_px: 270,
            mode: WalkMode::Taskbar,
            vertical_offset_px: 38,
            clip_at_taskbar: true,
            custom_left_px: 0,
            custom_right_px: 3837,
            custom_baseline_y_px: 2090,
            ..Settings::default()
        };

        // Primary taskbar mode (exact physical size & offset).
        let l_pri = desktop_for_display(&primary, &primary, &s, 1.0);
        assert_eq!(l_pri.left, 0);
        assert_eq!(l_pri.right, 3840);
        assert_eq!((l_pri.width, l_pri.height), (270, 270));
        assert_eq!(l_pri.y, 2100 - 270 + 38);
        assert_eq!(l_pri.visible, 270 - 38);

        // Secondary taskbar mode with clipping & negative screen origin.
        let l_sec_clip = desktop_for_display(&secondary, &primary, &s, 1.0);
        assert_eq!(l_sec_clip.left, -1920);
        assert_eq!(l_sec_clip.right, 0);
        assert_eq!((l_sec_clip.width, l_sec_clip.height), (180, 180));
        assert_eq!(l_sec_clip.y, 840 - 180 + 25);
        assert_eq!(l_sec_clip.visible, 180 - 25);

        // Secondary taskbar mode without clipping.
        s.clip_at_taskbar = false;
        let l_sec_unclip = desktop_for_display(&secondary, &primary, &s, 1.0);
        assert_eq!(l_sec_unclip.y, 840 - 180 + 25);
        assert_eq!(l_sec_unclip.visible, 180);

        // Secondary negative vertical offset.
        s.clip_at_taskbar = true;
        s.vertical_offset_px = -38;
        let l_sec_neg = desktop_for_display(&secondary, &primary, &s, 1.0);
        assert_eq!(l_sec_neg.y, 840 - 180 - 25);
        assert_eq!(l_sec_neg.visible, 180);

        // Primary CustomSegment preserves exact absolute coordinates & baseline.
        s.mode = WalkMode::CustomSegment;
        let l_custom_pri = desktop_for_display(&primary, &primary, &s, 1.0);
        assert_eq!(l_custom_pri.left, 0);
        assert_eq!(l_custom_pri.right, 3837);
        assert_eq!(l_custom_pri.height, 270);
        assert_eq!(l_custom_pri.y, 2090 - 270);
        assert_eq!(l_custom_pri.visible, 270);

        // Secondary CustomSegment keeps absolute coordinates & baseline unscaled while scaling sprite.
        s.custom_left_px = -1600;
        s.custom_right_px = -400;
        s.custom_baseline_y_px = 700;
        let l_custom_sec = desktop_for_display(&secondary, &primary, &s, 1.0);
        assert_eq!(l_custom_sec.left, -1600);
        assert_eq!(l_custom_sec.right, -400);
        assert_eq!(l_custom_sec.height, 180);
        assert_eq!(l_custom_sec.y, 700 - 180);
        assert_eq!(l_custom_sec.visible, 180);
    }

    #[test]
    fn under_rect_picks_largest_overlap_and_nearest_offscreen() {
        let primary = make_display(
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
            144,
            144,
        );
        let left_sec = make_display(
            r"\\.\DISPLAY2",
            Area {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1080,
            },
            Area {
                left: -1920,
                top: 0,
                right: 0,
                bottom: 1040,
            },
            60,
            96,
            96,
        );
        let displays = [primary, left_sec];

        // Straddling mostly on DISPLAY2 (60px left, 40px right) -> DISPLAY2.
        let mostly_left = Area {
            left: -60,
            top: 200,
            right: 40,
            bottom: 300,
        };
        assert_eq!(under_rect(&displays, mostly_left).info.id, r"\\.\DISPLAY2");

        // Straddling mostly on DISPLAY1 (30px left, 70px right) -> DISPLAY1.
        let mostly_right = Area {
            left: -30,
            top: 200,
            right: 70,
            bottom: 300,
        };
        assert_eq!(under_rect(&displays, mostly_right).info.id, r"\\.\DISPLAY1");

        // Offscreen to the left -> nearest DISPLAY2.
        let far_left = Area {
            left: -2500,
            top: 200,
            right: -2400,
            bottom: 300,
        };
        assert_eq!(under_rect(&displays, far_left).info.id, r"\\.\DISPLAY2");
    }
}
