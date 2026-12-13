use std::path::Path;
use std::time::{Duration, Instant};

use crate::gif_decode::{compute_frame_hashes, decode_scaled, DecodeError, ScaledFrame};
use crate::json::{write_live_ok, write_probe_ok, write_rejected};
use crate::overlay::{
    init_dpi_awareness, pump_messages, virtual_screen_rect, HighResTimer, LayeredWindow,
};

pub const DESKTOP_HEIGHT: u32 = 260;
pub const CURSOR_HEIGHT: u32 = 64;
pub const DESKTOP_SPEED_PX_S: f64 = 60.0;
pub const DESKTOP_LANE_PX: f64 = 1200.0;
pub const CURSOR_SPEED_PX_S: f64 = 600.0;
pub const CURSOR_SPAN_PX: f64 = 300.0;
pub const CURSOR_ACTIVE_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 240); // ~4.1667 ms (240 Hz)
pub const CURSOR_IDLE_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 30); // ~33.3333 ms (30 Hz)
pub const CURSOR_STATIONARY_GRACE: Duration = Duration::from_millis(150);
pub const DESKTOP_STEP_PERIOD: Duration = Duration::from_nanos(1_000_000_000 / 60); // ~16.6667 ms (60 Hz)

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveMode {
    Moving,
    Idle,
}

pub struct CursorPacer {
    last_pos: (i32, i32),
    stationary_since: Instant,
    idle: bool,
}

impl CursorPacer {
    pub fn new(now: Instant, init_x: i32, init_y: i32) -> Self {
        Self {
            last_pos: (init_x, init_y),
            stationary_since: now,
            idle: false,
        }
    }

    pub fn is_idle(&self) -> bool {
        self.idle
    }

    pub fn next_interval(
        &mut self,
        now: Instant,
        x: i32,
        y: i32,
        next_gif_frame_due: Option<Instant>,
    ) -> Duration {
        let moved = (x, y) != self.last_pos;
        self.last_pos = (x, y);

        if moved {
            self.stationary_since = now;
            self.idle = false;
            return CURSOR_ACTIVE_PERIOD;
        }

        if now.saturating_duration_since(self.stationary_since) < CURSOR_STATIONARY_GRACE {
            self.idle = false;
            return CURSOR_ACTIVE_PERIOD;
        }

        self.idle = true;
        if let Some(c_due) = next_gif_frame_due {
            if c_due > now {
                let until_frame = c_due - now;
                return until_frame.clamp(CURSOR_ACTIVE_PERIOD, CURSOR_IDLE_PERIOD);
            }
            return CURSOR_ACTIVE_PERIOD;
        }
        CURSOR_IDLE_PERIOD
    }
}

pub struct DesktopWalker {
    min_x: f64,
    max_x: f64,
    pub x: f64,
    dir: f64,
    speed_px_s: f64,
    pub mirrored: bool,
}

impl DesktopWalker {
    pub fn new(min_x: f64, max_x: f64, speed_px_s: f64) -> Self {
        Self {
            min_x,
            max_x: max_x.max(min_x),
            x: min_x,
            dir: 1.0,
            speed_px_s,
            mirrored: false,
        }
    }

    pub fn advance(&mut self, dt_s: f64) {
        if self.max_x <= self.min_x || dt_s <= 0.0 {
            self.x = self.min_x;
            return;
        }
        self.x += self.dir * self.speed_px_s * dt_s;
        while self.x > self.max_x || self.x < self.min_x {
            if self.x > self.max_x {
                self.x = self.max_x - (self.x - self.max_x);
                self.dir = -1.0;
                self.mirrored = true;
            }
            if self.x < self.min_x {
                self.x = self.min_x + (self.min_x - self.x);
                self.dir = 1.0;
                self.mirrored = false;
            }
        }
    }
}

pub fn triangle_wave_pos(elapsed_s: f64, speed_px_s: f64, span_px: f64) -> f64 {
    if span_px <= 0.0 || speed_px_s <= 0.0 {
        return 0.0;
    }
    let dist = elapsed_s.max(0.0) * speed_px_s;
    let period = 2.0 * span_px;
    let phase = dist % period;
    if phase <= span_px {
        phase
    } else {
        period - phase
    }
}

pub struct AnimClock {
    pub index: usize,
    next_due: Instant,
    pub changes: u64,
}

impl AnimClock {
    pub fn new(now: Instant, frames: &[ScaledFrame]) -> Self {
        let first_delay = frames.first().map(|f| f.delay_ms as u64).unwrap_or(100);
        Self {
            index: 0,
            next_due: now + Duration::from_millis(first_delay),
            changes: 0,
        }
    }

    pub fn update(&mut self, now: Instant, frames: &[ScaledFrame]) -> bool {
        if frames.len() <= 1 || now < self.next_due {
            return false;
        }
        let mut steps = 0usize;
        while now >= self.next_due && steps < 32 {
            self.index = (self.index + 1) % frames.len();
            self.changes += 1;
            let delay = Duration::from_millis(frames[self.index].delay_ms as u64);
            self.next_due += delay;
            steps += 1;
        }
        if now >= self.next_due {
            let delay = Duration::from_millis(frames[self.index].delay_ms as u64);
            self.next_due = now + delay;
        }
        true
    }

    pub fn next_due(&self, frames: &[ScaledFrame]) -> Option<Instant> {
        if frames.len() <= 1 {
            None
        } else {
            Some(self.next_due)
        }
    }
}

pub fn run_probe(input: &Path, output: &Path, no_hash: bool) -> i32 {
    let decoded = match decode_scaled(input, DESKTOP_HEIGHT) {
        Ok(d) => d,
        Err(DecodeError::Rejected(reason)) => {
            return match write_rejected(output, &reason) {
                Ok(()) => 0,
                Err(_) => 2,
            };
        }
        Err(DecodeError::Io(_)) => return 1,
    };

    let delays_ms: Vec<u32> = decoded.frames.iter().map(|f| f.delay_ms).collect();
    let hashes = if no_hash {
        Vec::new()
    } else {
        match compute_frame_hashes(input) {
            Ok(h) => h,
            Err(DecodeError::Rejected(reason)) => {
                return match write_rejected(output, &reason) {
                    Ok(()) => 0,
                    Err(_) => 2,
                };
            }
            Err(DecodeError::Io(_)) => return 1,
        }
    };

    match write_probe_ok(
        output,
        decoded.orig_width,
        decoded.orig_height,
        decoded.frames.len(),
        &delays_ms,
        decoded.first_ms,
        decoded.decode_ms,
        &hashes,
    ) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}

pub fn run_live(input: &Path, output: &Path, seconds: f64, mode: LiveMode) -> i32 {
    if !seconds.is_finite() || seconds <= 0.0 {
        return 1;
    }

    init_dpi_awareness();
    let ready_start = Instant::now();

    let desktop_anim = match decode_scaled(input, DESKTOP_HEIGHT) {
        Ok(d) => d,
        Err(DecodeError::Rejected(reason)) => {
            return match write_rejected(output, &reason) {
                Ok(()) => 0,
                Err(_) => 2,
            };
        }
        Err(DecodeError::Io(_)) => return 1,
    };

    let cursor_anim = match decode_scaled(input, CURSOR_HEIGHT) {
        Ok(d) => d,
        Err(DecodeError::Rejected(reason)) => {
            return match write_rejected(output, &reason) {
                Ok(()) => 0,
                Err(_) => 2,
            };
        }
        Err(DecodeError::Io(_)) => return 1,
    };

    let (vx, vy, vw, vh) = virtual_screen_rect();
    let off_x = vx.saturating_add(vw).saturating_add(4000);
    let off_y = vy.saturating_add(vh).saturating_add(4000);
    let cursor_off_y = off_y.saturating_add(desktop_anim.height as i32 + 128);

    let mut desktop_win =
        match LayeredWindow::new(desktop_anim.width, desktop_anim.height, off_x, off_y) {
            Ok(w) => w,
            Err(_) => return 3,
        };
    let mut cursor_win =
        match LayeredWindow::new(cursor_anim.width, cursor_anim.height, off_x, cursor_off_y) {
            Ok(w) => w,
            Err(_) => return 3,
        };

    if desktop_win
        .present(&desktop_anim.frames[0].bgra, false, off_x, off_y)
        .is_err()
        || cursor_win
            .present(&cursor_anim.frames[0].bgra, false, off_x, cursor_off_y)
            .is_err()
    {
        return 3;
    }
    desktop_win.show_no_activate();
    cursor_win.show_no_activate();
    pump_messages();

    let timer = match HighResTimer::new() {
        Ok(t) => t,
        Err(_) => return 3,
    };

    let ready_ms = ready_start.elapsed().as_secs_f64() * 1000.0;
    let run_start = Instant::now();
    let end_time = run_start + Duration::from_secs_f64(seconds);

    let lane_span = (DESKTOP_LANE_PX - desktop_anim.width as f64).max(1.0);
    let mut walker = DesktopWalker::new(off_x as f64, off_x as f64 + lane_span, DESKTOP_SPEED_PX_S);
    let mut desktop_clock = AnimClock::new(run_start, &desktop_anim.frames);
    let mut cursor_clock = AnimClock::new(run_start, &cursor_anim.frames);

    let mut next_desktop_move = run_start + DESKTOP_STEP_PERIOD;
    let mut cursor_pacer = CursorPacer::new(run_start, off_x, cursor_off_y);
    let mut next_cursor_poll = run_start + CURSOR_ACTIVE_PERIOD;
    let mut last_cursor_pos = (off_x, cursor_off_y);
    let mut prev_tick: Option<Instant> = None;
    let mut last_walker_time = run_start;
    let mut last_mirrored = walker.mirrored;

    let mut ticks: u64 = 0;
    let mut intervals_ms: Vec<f64> = Vec::with_capacity((seconds * 240.0) as usize + 16);

    loop {
        let now = Instant::now();
        if now >= end_time {
            break;
        }

        let mut next_wake = next_cursor_poll.min(next_desktop_move).min(end_time);
        if let Some(d_due) = desktop_clock.next_due(&desktop_anim.frames) {
            next_wake = next_wake.min(d_due);
        }
        if let Some(c_due) = cursor_clock.next_due(&cursor_anim.frames) {
            next_wake = next_wake.min(c_due);
        }

        if next_wake > now {
            timer.wait(next_wake - now);
        }

        let now = Instant::now();
        if now >= end_time {
            break;
        }

        pump_messages();

        // Advance desktop walker at ~60 Hz (independent of cursor poll cadence)
        let desktop_changed = desktop_clock.update(now, &desktop_anim.frames);
        let desktop_move_due = now >= next_desktop_move;
        if desktop_move_due {
            next_desktop_move += DESKTOP_STEP_PERIOD;
            if next_desktop_move <= now {
                next_desktop_move = now + DESKTOP_STEP_PERIOD;
            }
        }
        if desktop_move_due || desktop_changed {
            let dt_s = (now - last_walker_time).as_secs_f64();
            last_walker_time = now;
            walker.advance(dt_s);
            let dx = walker.x.round() as i32;
            let mirror_changed = walker.mirrored != last_mirrored;
            if desktop_changed || mirror_changed {
                last_mirrored = walker.mirrored;
                if desktop_win
                    .present(
                        &desktop_anim.frames[desktop_clock.index].bgra,
                        walker.mirrored,
                        dx,
                        off_y,
                    )
                    .is_err()
                {
                    return 3;
                }
            } else if desktop_win.move_to(dx, off_y).is_err() {
                return 3;
            }
        }

        // Advance cursor animation & cursor poll (240 Hz moving, ~30 Hz idle after 150 ms)
        let cursor_anim_changed = cursor_clock.update(now, &cursor_anim.frames);
        let cursor_poll_due = now >= next_cursor_poll;
        if cursor_poll_due {
            if let Some(prev) = prev_tick {
                intervals_ms.push((now - prev).as_secs_f64() * 1000.0);
            }
            prev_tick = Some(now);
            ticks += 1;

            let cx = match mode {
                LiveMode::Moving => {
                    let elapsed_s = (now - run_start).as_secs_f64();
                    off_x
                        + triangle_wave_pos(elapsed_s, CURSOR_SPEED_PX_S, CURSOR_SPAN_PX).round()
                            as i32
                }
                LiveMode::Idle => off_x,
            };
            last_cursor_pos = (cx, cursor_off_y);

            let next_period = cursor_pacer.next_interval(
                now,
                cx,
                cursor_off_y,
                cursor_clock.next_due(&cursor_anim.frames),
            );
            if cursor_pacer.is_idle() {
                next_cursor_poll = now + next_period;
            } else {
                next_cursor_poll += next_period;
                if next_cursor_poll <= now {
                    next_cursor_poll = now + next_period;
                }
            }
        }

        if cursor_anim_changed {
            if cursor_win
                .present(
                    &cursor_anim.frames[cursor_clock.index].bgra,
                    false,
                    last_cursor_pos.0,
                    last_cursor_pos.1,
                )
                .is_err()
            {
                return 3;
            }
        } else if cursor_poll_due
            && cursor_win
                .move_to(last_cursor_pos.0, last_cursor_pos.1)
                .is_err()
        {
            return 3;
        }
    }

    let elapsed_ms = run_start.elapsed().as_secs_f64() * 1000.0;
    drop(cursor_win);
    drop(desktop_win);

    match write_live_ok(
        output,
        ready_ms,
        elapsed_ms,
        ticks,
        &intervals_ms,
        desktop_clock.changes,
        cursor_clock.changes,
    ) {
        Ok(()) => 0,
        Err(_) => 2,
    }
}
