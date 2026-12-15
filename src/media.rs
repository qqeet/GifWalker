//! One replaceable pending request per role. All decoded images are immutable.
use crate::{
    gif_decode::{
        decode_for_display, DecodeError, DecodedAnimation, MAX_CACHE_BYTES, MAX_CANVAS_DIM,
        MAX_CANVAS_PIXELS, MAX_FRAMES,
    },
    profile::{Change, Profile, Role, Settings},
};
use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
    thread,
};
pub const DEFAULT: &[u8] = include_bytes!("../Assets/default-pet.gif");
pub const ROLES: [Role; 2] = [Role::Desktop, Role::Cursor];
pub fn index(r: Role) -> usize {
    usize::from(r == Role::Cursor)
}
pub fn height(s: &Settings, r: Role) -> u32 {
    if r == Role::Desktop {
        s.size_px as u32
    } else {
        s.cursor_size_px as u32
    }
}
pub fn path_ok(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("gif"))
}
pub fn same_raw_bytes(a: &Arc<Vec<u8>>, b: &Arc<Vec<u8>>) -> bool {
    Arc::ptr_eq(a, b) || **a == **b
}
const INVALID: &str = "無法匯入。請選擇有效的單一 GIF（上限 20 MiB），或縮小角色尺寸後重試。";

#[derive(Clone)]
pub enum Source {
    Builtin,
    File(PathBuf),
    Captured(Arc<Vec<u8>>),
}

pub struct Media {
    pub bytes: Arc<Vec<u8>>,
    pub animation: DecodedAnimation,
    pub requested: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GifLayout {
    canvas_w: u32,
    canvas_h: u32,
    frames: usize,
}

fn skip_gif_sub_blocks(bytes: &[u8], pos: &mut usize) -> bool {
    loop {
        if *pos >= bytes.len() {
            return false;
        }
        let len = bytes[*pos] as usize;
        *pos += 1;
        if len == 0 {
            return true;
        }
        let Some(next) = pos.checked_add(len) else {
            return false;
        };
        if next > bytes.len() {
            return false;
        }
        *pos = next;
    }
}

fn inspect_gif_layout(bytes: &[u8]) -> Option<GifLayout> {
    if bytes.len() < 13 || (&bytes[0..6] != b"GIF87a" && &bytes[0..6] != b"GIF89a") {
        return None;
    }
    let canvas_w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
    let canvas_h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
    let packed = bytes[10];
    let mut pos = 13usize;
    if (packed & 0x80) != 0 {
        let gct_bytes = 3usize << ((packed & 0x07) + 1);
        pos = pos.checked_add(gct_bytes)?;
        if pos > bytes.len() {
            return None;
        }
    }
    let mut frames = 0usize;
    let mut last_was_complete_image = false;
    while pos < bytes.len() {
        let tag = bytes[pos];
        pos += 1;
        match tag {
            0x2C => {
                if pos.checked_add(9).is_none_or(|end| end > bytes.len()) {
                    return None;
                }
                let img_packed = bytes[pos + 8];
                pos += 9;
                if (img_packed & 0x80) != 0 {
                    let lct_bytes = 3usize << ((img_packed & 0x07) + 1);
                    pos = pos.checked_add(lct_bytes)?;
                    if pos > bytes.len() {
                        return None;
                    }
                }
                if pos >= bytes.len() {
                    return None;
                }
                pos += 1; // LZW minimum code size
                if !skip_gif_sub_blocks(bytes, &mut pos) {
                    return None;
                }
                frames += 1;
                last_was_complete_image = true;
                if frames > MAX_FRAMES {
                    return Some(GifLayout {
                        canvas_w,
                        canvas_h,
                        frames,
                    });
                }
            }
            0x21 => {
                if pos >= bytes.len() {
                    return None;
                }
                pos += 1; // extension label
                if !skip_gif_sub_blocks(bytes, &mut pos) {
                    return None;
                }
                last_was_complete_image = false;
            }
            0x3B => {
                return Some(GifLayout {
                    canvas_w,
                    canvas_h,
                    frames,
                });
            }
            _ => return None,
        }
    }
    if last_was_complete_image {
        Some(GifLayout {
            canvas_w,
            canvas_h,
            frames,
        })
    } else {
        None
    }
}

fn layout_within_original_limits(layout: GifLayout) -> bool {
    layout.canvas_w > 0
        && layout.canvas_h > 0
        && layout.canvas_w <= MAX_CANVAS_DIM
        && layout.canvas_h <= MAX_CANVAS_DIM
        && (layout.canvas_w as usize)
            .checked_mul(layout.canvas_h as usize)
            .is_some_and(|p| p <= MAX_CANVAS_PIXELS)
        && layout.frames > 0
        && layout.frames <= MAX_FRAMES
}

fn height_fits_budget(
    layout: GifLayout,
    height: u32,
    max_width: u32,
    max_cache_bytes: usize,
) -> bool {
    let aspect = layout.canvas_w as f64 / layout.canvas_h.max(1) as f64;
    let (dst_w, dst_h) = crate::motion::fit(aspect, height.max(1), max_width);
    if dst_w > MAX_CANVAS_DIM {
        return false;
    }
    let Some(resampler_pixels) = (dst_w as usize).checked_mul(layout.canvas_h as usize) else {
        return false;
    };
    if resampler_pixels > MAX_CANVAS_PIXELS {
        return false;
    }
    let Some(frame_bytes) = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|p| p.checked_mul(4))
    else {
        return false;
    };
    let Some(total_bytes) = frame_bytes.checked_mul(layout.frames) else {
        return false;
    };
    total_bytes <= max_cache_bytes
}

fn choose_safe_decode_height(
    layout: GifLayout,
    requested: u32,
    reference: Option<u32>,
    max_width: u32,
    max_cache_bytes: usize,
) -> Option<u32> {
    if !layout_within_original_limits(layout) {
        return None;
    }
    let requested = requested.max(1);
    if height_fits_budget(layout, requested, max_width, max_cache_bytes) {
        return Some(requested);
    }
    if !height_fits_budget(layout, 1, max_width, max_cache_bytes) {
        return None;
    }
    let mut lo = 1u32;
    let mut hi = requested.saturating_sub(1).max(1);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if height_fits_budget(layout, mid, max_width, max_cache_bytes) {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    if let Some(ref_h) = reference {
        let ref_h = ref_h.max(1);
        if ref_h < requested {
            return Some(lo.min(ref_h));
        }
    }
    Some(lo)
}

fn is_display_budget_error(err: &DecodeError) -> bool {
    matches!(
        err,
        DecodeError::Rejected(msg)
            if msg == "decoded cache exceeds memory limit"
                || msg == "cache size overflow"
                || msg == "display buffer limit or cancellation"
    )
}

impl Media {
    pub fn decode(
        source: &Source,
        role: Role,
        requested: u32,
        cancel: impl Fn() -> bool,
    ) -> Result<Self, &'static str> {
        Self::decode_with_budget(source, role, requested, None, MAX_CACHE_BYTES, cancel)
    }

    pub(crate) fn decode_with_budget(
        source: &Source,
        role: Role,
        requested: u32,
        reference: Option<u32>,
        max_cache_bytes: usize,
        cancel: impl Fn() -> bool,
    ) -> Result<Self, &'static str> {
        if cancel() {
            return Err(INVALID);
        }
        let requested = requested.max(1);
        let budget = max_cache_bytes.min(MAX_CACHE_BYTES);
        let bytes = match source {
            Source::Builtin => Arc::new(DEFAULT.to_vec()),
            Source::Captured(b) => b.clone(),
            Source::File(path) => {
                if !path_ok(path) {
                    return Err(INVALID);
                }
                let f = File::open(path).map_err(|_| INVALID)?;
                let meta = f.metadata().map_err(|_| INVALID)?;
                const MAX: u64 = 20 * 1024 * 1024;
                if !meta.is_file() || meta.len() > MAX {
                    return Err(INVALID);
                }
                let mut b = Vec::new();
                f.take(MAX + 1).read_to_end(&mut b).map_err(|_| INVALID)?;
                if b.len() as u64 > MAX {
                    return Err(INVALID);
                }
                Arc::new(b)
            }
        };
        if cancel() {
            return Err(INVALID);
        }
        let max_width = if role == Role::Cursor { 1024 } else { 8192 };
        let mut decode_h = requested;
        if let Some(layout) = inspect_gif_layout(&bytes) {
            if let Some(safe_h) =
                choose_safe_decode_height(layout, requested, reference, max_width, budget)
            {
                decode_h = safe_h;
            } else if layout_within_original_limits(layout) {
                return Err(INVALID);
            }
        }
        let mut tried_reference = reference.is_none_or(|r| r.max(1) >= decode_h);
        let animation = loop {
            if cancel() {
                return Err(INVALID);
            }
            match decode_for_display(&bytes, decode_h, max_width, &cancel) {
                Ok(anim) => {
                    let used: usize = anim.frames.iter().map(|f| f.bgra.len()).sum();
                    if used <= budget {
                        break anim;
                    }
                }
                Err(err) => {
                    if cancel() || !is_display_budget_error(&err) {
                        return Err(INVALID);
                    }
                }
            }
            if decode_h <= 1 {
                return Err(INVALID);
            }
            let next_h = if !tried_reference {
                tried_reference = true;
                reference.unwrap().max(1).min(decode_h - 1)
            } else {
                (decode_h / 2).max(1)
            };
            if next_h >= decode_h {
                return Err(INVALID);
            }
            decode_h = next_h;
        };
        Ok(Self {
            bytes,
            animation,
            requested,
        })
    }
    pub fn aspect(&self) -> f64 {
        self.animation.orig_width as f64 / self.animation.orig_height.max(1) as f64
    }
    pub fn same_bytes(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.bytes, &other.bytes) || *self.bytes == *other.bytes
    }
    pub fn cache_bytes(&self) -> usize {
        self.animation.frames.iter().map(|f| f.bgra.len()).sum()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    Initial,
    Pick,
    Drop,
    Resize,
}

struct Request {
    generation: u64,
    source: Source,
    size: u32,
    reference: Option<u32>,
    purpose: Purpose,
}
pub struct Loaded {
    pub role: Role,
    pub purpose: Purpose,
    pub source: Source,
    pub requested: u32,
    pub media: Result<Arc<Media>, &'static str>,
    generation: u64,
}

pub struct Decoder {
    generation: Arc<AtomicU64>,
    sender: SyncSender<Request>,
    returned: Receiver<Loaded>,
    pending: Option<Request>,
    pub waiting: Option<Purpose>,
    waiting_size: Option<u32>,
    waiting_bytes: Option<Arc<Vec<u8>>>,
}
impl Decoder {
    pub fn new(role: Role) -> Self {
        Self::new_with_budget(role, MAX_CACHE_BYTES)
    }
    pub(crate) fn new_with_budget(role: Role, cache_budget: usize) -> Self {
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        let (done, returned) = mpsc::sync_channel(1);
        let generation = Arc::new(AtomicU64::new(0));
        let latest = generation.clone();
        let budget = cache_budget.min(MAX_CACHE_BYTES);
        thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                let stale = || latest.load(Ordering::Acquire) != req.generation;
                if stale() {
                    continue;
                }
                let media = Media::decode_with_budget(
                    &req.source,
                    role,
                    req.size,
                    req.reference,
                    budget,
                    stale,
                )
                .map(Arc::new);
                if !stale()
                    && done
                        .send(Loaded {
                            role,
                            source: req.source,
                            purpose: req.purpose,
                            requested: req.size,
                            generation: req.generation,
                            media,
                        })
                        .is_err()
                {
                    break;
                }
            }
        });
        Self {
            generation,
            sender: tx,
            returned,
            pending: None,
            waiting: None,
            waiting_size: None,
            waiting_bytes: None,
        }
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
    pub fn is_waiting(&self) -> bool {
        self.waiting.is_some()
    }
    pub fn is_waiting_for_captured(&self, bytes: &Arc<Vec<u8>>, size: u32) -> bool {
        self.waiting_size == Some(size)
            && self
                .waiting_bytes
                .as_ref()
                .is_some_and(|b| same_raw_bytes(b, bytes))
    }
    pub fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.pending = None;
        self.waiting = None;
        self.waiting_size = None;
        self.waiting_bytes = None;
        while self.returned.try_recv().is_ok() {}
    }
    pub fn submit(&mut self, source: Source, size: u32, purpose: Purpose) {
        self.submit_with_reference(source, size, None, purpose);
    }
    pub fn submit_with_reference(
        &mut self,
        source: Source,
        size: u32,
        reference: Option<u32>,
        purpose: Purpose,
    ) {
        self.cancel();
        self.waiting = Some(purpose);
        self.waiting_size = Some(size);
        self.waiting_bytes = match &source {
            Source::Captured(b) => Some(b.clone()),
            _ => None,
        };
        self.pending = Some(Request {
            generation: self.generation.load(Ordering::Acquire),
            source,
            size,
            reference,
            purpose,
        });
        self.send_pending();
    }
    fn send_pending(&mut self) {
        if let Some(req) = self.pending.take() {
            match self.sender.try_send(req) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(job)) => self.pending = Some(job),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    self.waiting = None;
                    self.waiting_size = None;
                    self.waiting_bytes = None;
                }
            }
        }
    }
    pub fn poll(&mut self) -> Option<Loaded> {
        self.send_pending();
        let current = self.generation.load(Ordering::Acquire);
        let mut ready = None;
        while let Ok(done) = self.returned.try_recv() {
            if done.generation == current {
                self.waiting = None;
                self.waiting_size = None;
                self.waiting_bytes = None;
                ready = Some(done);
                break;
            }
        }
        self.send_pending();
        ready
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        self.cancel();
    }
}

const MAX_SLOT_CACHE_ENTRIES: usize = 3;
const MAX_SLOT_CACHE_BYTES: usize = 128 * 1024 * 1024;

pub struct Slot {
    pub decoder: Decoder,
    pub saved: Arc<Media>,
    pub staged: Option<Arc<Media>>,
    pub change: Change,
    committed_bytes: Arc<Vec<u8>>,
    cached_committed: Vec<Arc<Media>>,
    failed_committed: Option<(Arc<Vec<u8>>, u32)>,
    cache_budget: usize,
}
impl Slot {
    pub fn new(profile: &Profile, role: Role) -> Result<Self, String> {
        let size = height(&profile.settings, role);
        Self::new_with_height(profile, role, size)
    }
    pub fn new_with_height(profile: &Profile, role: Role, initial_h: u32) -> Result<Self, String> {
        Self::new_with_height_and_budget(profile, role, initial_h, MAX_CACHE_BYTES)
    }
    pub(crate) fn new_with_height_and_budget(
        profile: &Profile,
        role: Role,
        initial_h: u32,
        cache_budget: usize,
    ) -> Result<Self, String> {
        let budget = cache_budget.min(MAX_CACHE_BYTES);
        let mut decoder = Decoder::new_with_budget(role, budget);
        let size = initial_h.max(1);
        let fallback_size = height(&profile.settings, role).max(1);
        let bytes = profile.bytes(role);
        let default = Arc::new(
            Media::decode_with_budget(
                &Source::Builtin,
                role,
                size,
                Some(fallback_size),
                budget,
                || false,
            )
            .or_else(|_| {
                Media::decode_with_budget(
                    &Source::Builtin,
                    role,
                    fallback_size,
                    None,
                    budget,
                    || false,
                )
            })?,
        );
        let committed_bytes = if bytes == DEFAULT {
            default.bytes.clone()
        } else {
            let committed = Arc::new(bytes);
            decoder.submit_with_reference(
                Source::Captured(committed.clone()),
                size,
                Some(fallback_size),
                Purpose::Initial,
            );
            committed
        };
        Ok(Self {
            decoder,
            saved: default,
            staged: None,
            change: Change::Keep,
            committed_bytes,
            cached_committed: Vec::new(),
            failed_committed: None,
            cache_budget: budget,
        })
    }
    pub(crate) fn cache_budget(&self) -> usize {
        self.cache_budget
    }
    pub fn visible(&self) -> &Arc<Media> {
        self.staged.as_ref().unwrap_or(&self.saved)
    }
    pub fn committed_bytes(&self) -> &Arc<Vec<u8>> {
        &self.committed_bytes
    }
    pub fn saved_matches_committed_bytes(&self) -> bool {
        same_raw_bytes(&self.saved.bytes, &self.committed_bytes)
    }
    pub fn saved_matches_committed(&self, desired_h: u32) -> bool {
        self.saved_matches_committed_bytes() && self.saved.requested == desired_h
    }
    pub fn has_pending_import(&self) -> bool {
        matches!(self.decoder.waiting, Some(Purpose::Pick | Purpose::Drop))
    }
    fn store_inactive_cached(&mut self, media: Arc<Media>) {
        if !same_raw_bytes(&media.bytes, &self.committed_bytes) {
            return;
        }
        if self.saved_matches_committed_bytes() && self.saved.requested == media.requested {
            return;
        }
        self.cached_committed
            .retain(|m| m.requested != media.requested);
        self.cached_committed.push(media);
        while self.cached_committed.len() > MAX_SLOT_CACHE_ENTRIES {
            self.cached_committed.remove(0);
        }
        let active_bytes = if self.saved_matches_committed_bytes() {
            self.saved.cache_bytes()
        } else {
            0
        };
        while !self.cached_committed.is_empty() {
            let inactive_bytes: usize = self.cached_committed.iter().map(|m| m.cache_bytes()).sum();
            if active_bytes.saturating_add(inactive_bytes) <= MAX_SLOT_CACHE_BYTES {
                break;
            }
            self.cached_committed.remove(0);
        }
    }
    fn swap_saved_with_cached(&mut self, desired_h: u32) -> bool {
        let Some(pos) = self.cached_committed.iter().position(|m| {
            m.requested == desired_h && same_raw_bytes(&m.bytes, &self.committed_bytes)
        }) else {
            return false;
        };
        let next = self.cached_committed.remove(pos);
        let prev = std::mem::replace(&mut self.saved, next);
        self.store_inactive_cached(prev);
        true
    }
    pub fn accept_committed_media(&mut self, media: Arc<Media>, desired_h: u32) -> bool {
        if !same_raw_bytes(&media.bytes, &self.committed_bytes) {
            return false;
        }
        let desired_h = desired_h.max(1);
        if media.requested == desired_h || !self.saved_matches_committed(desired_h) {
            self.cached_committed
                .retain(|m| m.requested != media.requested);
            let prev = std::mem::replace(&mut self.saved, media);
            self.store_inactive_cached(prev);
        } else {
            self.store_inactive_cached(media);
        }
        true
    }
    pub fn commit_media(&mut self, media: Arc<Media>) {
        let same_bytes = same_raw_bytes(&media.bytes, &self.committed_bytes);
        if !same_bytes {
            self.cached_committed.clear();
        } else {
            self.cached_committed
                .retain(|m| m.requested != media.requested);
        }
        self.committed_bytes = media.bytes.clone();
        let prev = std::mem::replace(&mut self.saved, media);
        if same_bytes {
            self.store_inactive_cached(prev);
        }
        self.staged = None;
        self.change = Change::Keep;
        self.failed_committed = None;
    }
    pub fn commit_bytes(&mut self, bytes: Arc<Vec<u8>>, media: Option<Arc<Media>>) {
        let same_bytes = same_raw_bytes(&bytes, &self.committed_bytes);
        if !same_bytes {
            self.cached_committed.clear();
        }
        self.committed_bytes = bytes;
        if let Some(m) = media {
            self.cached_committed.retain(|c| c.requested != m.requested);
            let prev = std::mem::replace(&mut self.saved, m);
            if same_bytes {
                self.store_inactive_cached(prev);
            }
        }
        self.staged = None;
        self.change = Change::Keep;
        self.failed_committed = None;
    }
    pub fn mark_committed_decode_failed(&mut self, bytes: &Arc<Vec<u8>>, size: u32) {
        if same_raw_bytes(bytes, &self.committed_bytes) {
            self.failed_committed = Some((self.committed_bytes.clone(), size));
        }
    }
    pub fn ensure_committed(&mut self, desired_h: u32) {
        self.ensure_committed_with_reference(desired_h, desired_h);
    }
    pub fn ensure_committed_with_reference(&mut self, desired_h: u32, reference_h: u32) {
        let desired_h = desired_h.max(1);
        if self.has_pending_import() {
            return;
        }
        if self.saved_matches_committed(desired_h) {
            if matches!(
                self.decoder.waiting,
                Some(Purpose::Initial | Purpose::Resize)
            ) {
                self.decoder.cancel();
            }
            return;
        }
        if self.swap_saved_with_cached(desired_h) {
            if matches!(
                self.decoder.waiting,
                Some(Purpose::Initial | Purpose::Resize)
            ) {
                self.decoder.cancel();
            }
            return;
        }
        if matches!(
            self.decoder.waiting,
            Some(Purpose::Initial | Purpose::Resize)
        ) && self
            .decoder
            .is_waiting_for_captured(&self.committed_bytes, desired_h)
        {
            return;
        }
        if let Some((ref failed_bytes, failed_h)) = self.failed_committed {
            if same_raw_bytes(failed_bytes, &self.committed_bytes) && failed_h == desired_h {
                if matches!(
                    self.decoder.waiting,
                    Some(Purpose::Initial | Purpose::Resize)
                ) {
                    self.decoder.cancel();
                }
                return;
            }
        }
        let purpose = if self.saved_matches_committed_bytes() {
            Purpose::Resize
        } else {
            Purpose::Initial
        };
        self.decoder.submit_with_reference(
            Source::Captured(self.committed_bytes.clone()),
            desired_h,
            Some(reference_h.max(1)),
            purpose,
        );
    }
    pub fn revert(&mut self) {
        if matches!(self.decoder.waiting, Some(Purpose::Pick)) {
            self.decoder.cancel();
        }
        self.staged = None;
        self.change = Change::Keep;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

    fn make_test_gif(w: u16, h: u16, frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let palette = [0x20, 0x80, 0xD0, 0xD0, 0x60, 0x20];
        let mut enc = gif::Encoder::new(&mut out, w, h, &palette).unwrap();
        enc.set_repeat(gif::Repeat::Infinite).unwrap();
        for i in 0..frames {
            let mut frame = gif::Frame::from_indexed_pixels(
                w,
                h,
                vec![(i % 2) as u8; usize::from(w) * usize::from(h)],
                None,
            );
            frame.delay = 5;
            enc.write_frame(&frame).unwrap();
        }
        drop(enc);
        out
    }

    #[test]
    fn oversized_scaled_decode_budget_planning_and_safe_limits() {
        // 400 frames at 480x270 fits 512 MiB (~198 MiB), while 2x 960x540 exceeds 512 MiB (~791 MiB).
        let layout = GifLayout {
            canvas_w: 480,
            canvas_h: 270,
            frames: 400,
        };
        assert!(height_fits_budget(layout, 270, 8192, MAX_CACHE_BYTES));
        assert!(!height_fits_budget(layout, 540, 8192, MAX_CACHE_BYTES));

        // Falls back to safe reference height 270 when provided, or largest safe height when omitted.
        assert_eq!(
            choose_safe_decode_height(layout, 540, Some(270), 8192, MAX_CACHE_BYTES),
            Some(270)
        );
        let max_safe = choose_safe_decode_height(layout, 540, None, 8192, MAX_CACHE_BYTES).unwrap();
        assert!((270..540).contains(&max_safe));
        assert!(height_fits_budget(layout, max_safe, 8192, MAX_CACHE_BYTES));
        assert!(!height_fits_budget(
            layout,
            max_safe + 1,
            8192,
            MAX_CACHE_BYTES
        ));

        // When even reference exceeds budget (e.g. 1500 frames), falls back below reference.
        let heavier = GifLayout {
            canvas_w: 480,
            canvas_h: 270,
            frames: 1500,
        };
        let smaller =
            choose_safe_decode_height(heavier, 540, Some(270), 8192, MAX_CACHE_BYTES).unwrap();
        assert!(smaller < 270);
        assert!(height_fits_budget(heavier, smaller, 8192, MAX_CACHE_BYTES));

        // Cursor role respects max_width = 1024 and falls back cleanly when oversized.
        let cursor_heavy = GifLayout {
            canvas_w: 256,
            canvas_h: 256,
            frames: 800,
        };
        assert!(!height_fits_budget(
            cursor_heavy,
            512,
            1024,
            MAX_CACHE_BYTES
        ));
        assert_eq!(
            choose_safe_decode_height(cursor_heavy, 512, Some(256), 1024, MAX_CACHE_BYTES),
            Some(256)
        );

        // Original safe decode limits are preserved: invalid canvas or >MAX_FRAMES are never shrunk.
        assert_eq!(
            choose_safe_decode_height(
                GifLayout {
                    canvas_w: 480,
                    canvas_h: 270,
                    frames: MAX_FRAMES + 1,
                },
                540,
                Some(270),
                8192,
                MAX_CACHE_BYTES,
            ),
            None
        );
        assert_eq!(
            choose_safe_decode_height(
                GifLayout {
                    canvas_w: MAX_CANVAS_DIM + 1,
                    canvas_h: 100,
                    frames: 1,
                },
                100,
                Some(100),
                8192,
                MAX_CACHE_BYTES,
            ),
            None
        );
        assert_eq!(
            choose_safe_decode_height(
                GifLayout {
                    canvas_w: 5000,
                    canvas_h: 5000,
                    frames: 1,
                },
                100,
                Some(100),
                8192,
                MAX_CACHE_BYTES,
            ),
            None
        );
    }

    #[test]
    fn oversized_scaled_decode_fallback_and_cancellation() {
        // 20 frames 64x36: at 36px -> 184,320 B <= 200 KiB; at 72px (128x72) -> 737,280 B > 200 KiB.
        let bytes = Arc::new(make_test_gif(64, 36, 20));
        let layout = inspect_gif_layout(&bytes).unwrap();
        assert_eq!(
            layout,
            GifLayout {
                canvas_w: 64,
                canvas_h: 36,
                frames: 20,
            }
        );

        let budget = 200 * 1024;
        let media = Media::decode_with_budget(
            &Source::Captured(bytes.clone()),
            Role::Desktop,
            72,
            Some(36),
            budget,
            || false,
        )
        .unwrap();
        assert_eq!(media.requested, 72);
        assert_eq!(media.animation.height, 36);
        assert_eq!(media.animation.width, 64);
        assert!(media.cache_bytes() <= budget);

        // Missing trailer GIFs are also inspected and fall back cleanly.
        let mut no_trailer = (*bytes).clone();
        assert_eq!(no_trailer.pop(), Some(0x3B));
        let nt_media = Media::decode_with_budget(
            &Source::Captured(Arc::new(no_trailer)),
            Role::Cursor,
            72,
            Some(36),
            budget,
            || false,
        )
        .unwrap();
        assert_eq!(nt_media.requested, 72);
        assert_eq!(nt_media.animation.height, 36);
        assert!(nt_media.cache_bytes() <= budget);

        // Cancellation aborts immediately without falling back.
        let cancelled = AtomicBool::new(true);
        assert!(Media::decode_with_budget(
            &Source::Captured(bytes),
            Role::Desktop,
            72,
            Some(36),
            budget,
            || cancelled.load(AtomicOrdering::Relaxed),
        )
        .is_err());

        // Corrupt bytes remain rejected.
        assert!(Media::decode_with_budget(
            &Source::Captured(Arc::new(b"not a gif".to_vec())),
            Role::Desktop,
            72,
            Some(36),
            budget,
            || false,
        )
        .is_err());
    }
}
