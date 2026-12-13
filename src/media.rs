//! One replaceable pending request per role. All decoded images are immutable.
use crate::{
    gif_decode::{decode_for_display, DecodedAnimation},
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

impl Media {
    pub fn decode(
        source: &Source,
        role: Role,
        requested: u32,
        cancel: impl Fn() -> bool,
    ) -> Result<Self, &'static str> {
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
        let max_width = if role == Role::Cursor { 1024 } else { 8192 };
        let animation =
            decode_for_display(&bytes, requested, max_width, cancel).map_err(|_| INVALID)?;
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
        let (tx, rx) = mpsc::sync_channel::<Request>(1);
        let (done, returned) = mpsc::sync_channel(1);
        let generation = Arc::new(AtomicU64::new(0));
        let latest = generation.clone();
        thread::spawn(move || {
            while let Ok(req) = rx.recv() {
                let stale = || latest.load(Ordering::Acquire) != req.generation;
                if stale() {
                    continue;
                }
                let media = Media::decode(&req.source, role, req.size, stale).map(Arc::new);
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

pub struct Slot {
    pub decoder: Decoder,
    pub saved: Arc<Media>,
    pub staged: Option<Arc<Media>>,
    pub change: Change,
    committed_bytes: Arc<Vec<u8>>,
    failed_committed: Option<(Arc<Vec<u8>>, u32)>,
}
impl Slot {
    pub fn new(profile: &Profile, role: Role) -> Result<Self, String> {
        let mut decoder = Decoder::new(role);
        let size = height(&profile.settings, role);
        let bytes = profile.bytes(role);
        let default = Arc::new(Media::decode(&Source::Builtin, role, size, || false)?);
        let committed_bytes = if bytes == DEFAULT {
            default.bytes.clone()
        } else {
            let committed = Arc::new(bytes);
            decoder.submit(Source::Captured(committed.clone()), size, Purpose::Initial);
            committed
        };
        Ok(Self {
            decoder,
            saved: default,
            staged: None,
            change: Change::Keep,
            committed_bytes,
            failed_committed: None,
        })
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
    pub fn commit_media(&mut self, media: Arc<Media>) {
        self.committed_bytes = media.bytes.clone();
        self.saved = media;
        self.staged = None;
        self.change = Change::Keep;
        self.failed_committed = None;
    }
    pub fn commit_bytes(&mut self, bytes: Arc<Vec<u8>>, media: Option<Arc<Media>>) {
        self.committed_bytes = bytes;
        if let Some(m) = media {
            self.saved = m;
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
        self.decoder.submit(
            Source::Captured(self.committed_bytes.clone()),
            desired_h,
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
