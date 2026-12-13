mod settings;
pub use settings::*;
#[cfg(windows)]
pub mod startup;
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const DEFAULT_GIF: &[u8] = include_bytes!("../Assets/default-pet.gif");
const MAX_GIF: u64 = 20 * 1024 * 1024;
const MAX_JSON: u64 = 4 * 1024 * 1024;
const PRIMARY: &str = "settings.json";
const BACKUP: &str = "settings.json.bak";
const ROLES: [Role; 2] = [Role::Desktop, Role::Cursor];
const IO_ERROR: &str = "無法讀寫設定或角色圖檔，原有設定保持不變。";

#[derive(Clone)]
pub enum Change {
    Keep,
    Default,
    /// Immutable bytes captured and decoded by the controller, never re-read from the original.
    Import(PathBuf, Vec<u8>),
}

pub struct Profile {
    pub settings: Settings,
    /// Settings dialog is shown automatically on initial profile creation.
    pub first_run: bool,
    root: PathBuf,
}

// No path, raw data or underlying I/O errors are returned to logs.
fn read_opt(path: &Path, limit: u64) -> io::Result<Option<Vec<u8>>> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(bytes))
}

fn link(path: &Path) -> io::Result<bool> {
    match path.symlink_metadata() {
        Ok(m) => {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                Ok(m.file_attributes() & 0x400 != 0)
            }
            #[cfg(not(windows))]
            {
                Ok(m.file_type().is_symlink())
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn managed(root: &Path, name: &str) -> Option<PathBuf> {
    // Accept managed relative asset names under assets/. Reject absolute
    // paths, parent components, alternate streams and junctions.
    let (dir, leaf) = name.split_once(['/', '\\'])?;
    if !dir.eq_ignore_ascii_case("assets")
        || leaf.contains(['/', '\\', ':'])
        || !leaf.to_ascii_lowercase().ends_with(".gif")
    {
        return None;
    }
    let assets = root.join("assets");
    let path = assets.join(leaf);
    if link(&assets).ok()? || link(&path).ok()? {
        return None;
    }
    Some(path)
}

fn asset_name(data: &[u8]) -> String {
    format!("assets/{:x}.gif", Sha256::digest(data))
}

// Keep expensive frame compositing on the controller's decode worker. Here
// validate GIF framing, bounded geometry, and availability of image data.
fn valid_gif(bytes: &[u8]) -> bool {
    if bytes.len() as u64 > MAX_GIF || !matches!(bytes.get(..6), Some(b"GIF87a" | b"GIF89a")) {
        return false;
    }
    let mut options = gif::DecodeOptions::new();
    options.skip_frame_decoding(true);
    options.check_frame_consistency(true);
    if let Some(limit) = std::num::NonZeroU64::new(64 * 1024 * 1024) {
        options.set_memory_limit(gif::MemoryLimit::Bytes(limit));
    }
    let reader = crate::gif_decode::GifTrailerReader::new(bytes);
    let Ok(mut decoder) = options.read_info(reader) else {
        return false;
    };
    let (w, h) = (u32::from(decoder.width()), u32::from(decoder.height()));
    if w == 0
        || h == 0
        || w > crate::gif_decode::MAX_CANVAS_DIM
        || h > crate::gif_decode::MAX_CANVAS_DIM
        || (w as usize) * (h as usize) > crate::gif_decode::MAX_CANVAS_PIXELS
    {
        return false;
    }
    let mut n = 0;
    loop {
        match decoder.read_next_frame() {
            Ok(Some(f))
                if f.width > 0
                    && f.height > 0
                    && f.buffer.len() >= 2
                    && n < crate::gif_decode::MAX_FRAMES =>
            {
                n += 1
            }
            Ok(None) => return n > 0,
            _ => return false,
        }
    }
}

fn read_asset(
    root: &Path,
    settings: &Settings,
    role: Role,
    legacy: bool,
) -> io::Result<Option<Vec<u8>>> {
    let (original, name) = settings.paths(role);
    let file = if name.is_empty() {
        if !legacy
            || !Path::new(original).is_absolute()
            || original.starts_with(r"\\")
            || original.starts_with("//")
            || !original.to_ascii_lowercase().ends_with(".gif")
        {
            return Ok(None);
        }
        PathBuf::from(original)
    } else if let Some(p) = managed(root, name) {
        p
    } else {
        return Ok(None);
    };
    let bytes = match read_opt(&file, MAX_GIF) {
        Ok(Some(b)) => b,
        Ok(None) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::InvalidData || name.is_empty() => return Ok(None),
        Err(e) => return Err(e),
    };
    if !valid_gif(&bytes) {
        return Ok(None);
    }
    if let Some(stem) = file.file_stem().and_then(|x| x.to_str()) {
        if !name.is_empty()
            && stem.len() == 64
            && stem.bytes().all(|x| x.is_ascii_hexdigit())
            && !name
                .replace('\\', "/")
                .eq_ignore_ascii_case(&asset_name(&bytes))
        {
            return Ok(None);
        }
    }
    Ok(Some(bytes))
}

fn atomic_write(target: &Path, data: &[u8]) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let parent = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    if link(parent)? || link(target)? {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let (tmp, mut file) = loop {
        let tmp = parent.join(format!(
            ".gw-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    file.write_all(data)?;
    file.sync_all()?;
    drop(file);
    // Same directory: std::fs::rename uses MoveFileExW(REPLACE_EXISTING) on Windows.
    fs::rename(tmp, target)
}

fn install(root: &Path, data: &[u8]) -> io::Result<String> {
    let name = asset_name(data);
    let path = managed(root, &name).ok_or(io::ErrorKind::PermissionDenied)?;
    fs::create_dir_all(root.join("assets"))?;
    if read_opt(&path, MAX_GIF)?.as_deref() != Some(data) {
        atomic_write(&path, data)?;
    }
    Ok(name)
}

fn persist(root: &Path, next: &Settings) -> io::Result<()> {
    let data = serde_json::to_vec_pretty(next)?;
    if data.len() as u64 > MAX_JSON {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let primary = root.join(PRIMARY);
    // The previous settings and the immutable assets they reference remain a
    // complete generation even if the final rename fails or the process exits.
    if let Some(old) = read_opt(&primary, MAX_JSON)? {
        if Settings::parse(&old).is_some() && old != data {
            atomic_write(&root.join(BACKUP), &old)?;
        }
    }
    atomic_write(&primary, &data)
}

fn load(root: &Path) -> io::Result<Option<(Settings, bool)>> {
    let mut exists = false;
    let mut first_err: Option<io::Error> = None;
    for (name, recovered) in [(PRIMARY, false), (BACKUP, true)] {
        let path = root.join(name);
        if link(&path)? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match read_opt(&path, MAX_JSON) {
            Ok(Some(raw)) => {
                exists = true;
                if let Some(s) = Settings::parse(&raw) {
                    return Ok(Some((s, recovered)));
                }
            }
            Ok(None) => {}
            Err(e) => {
                exists = true;
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    if let Some(e) = first_err {
        return Err(e);
    }
    Ok(exists.then(|| (Settings::default(), true)))
}

impl Profile {
    fn local_app_data() -> Result<PathBuf, String> {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty())
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(PathBuf::from)
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(|p| p.join("AppData").join("Local"))
            })
            .ok_or_else(|| IO_ERROR.to_owned())
    }

    pub fn default_dir() -> Result<PathBuf, String> {
        Ok(Self::local_app_data()?.join("GifWalker"))
    }

    /// Opens a profile directory in-place, recovering from backup or migrating legacy GIF paths.
    pub fn open_in_place(root: &Path) -> Result<Self, String> {
        Self::try_open_in_place(root).map_err(|_| IO_ERROR.to_owned())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn bytes(&self, role: Role) -> Vec<u8> {
        read_asset(&self.root, &self.settings, role, false)
            .ok()
            .flatten()
            .unwrap_or_else(|| DEFAULT_GIF.to_vec())
    }

    /// Persists settings and managed GIF assets atomically.
    /// Startup registry synchronization is handled separately by the controller.
    pub fn save(
        &mut self,
        mut settings: Settings,
        desktop: Change,
        cursor: Change,
    ) -> Result<(), String> {
        settings.normalize();
        for (key, value) in &self.settings.extra {
            settings
                .extra
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        let changes = [desktop, cursor];
        if changes
            .iter()
            .any(|c| matches!(c,Change::Import(_,bytes) if !valid_gif(bytes)))
        {
            return Err("GIF 圖檔無效，已保留原設定。".into());
        }
        for (role, change) in ROLES.into_iter().zip(changes) {
            let (path, name) = match change {
                Change::Keep => {
                    let (old, managed) = self.settings.paths(role);
                    (old.to_owned(), managed.to_owned())
                }
                Change::Default => (String::new(), String::new()),
                Change::Import(path, bytes) => (
                    path.to_string_lossy().into_owned(),
                    install(&self.root, &bytes).map_err(|_| IO_ERROR)?,
                ),
            };
            settings.set_paths(role, path, name);
        }
        persist(&self.root, &settings).map_err(|_| IO_ERROR)?;
        self.settings = settings;
        Ok(())
    }

    /// Reverts `start_with_windows` in primary JSON without overwriting the previous valid `.bak`.
    pub fn revert_startup(&mut self, enabled: bool) -> Result<(), String> {
        let mut next = self.settings.clone();
        next.start_with_windows = enabled;
        let data = serde_json::to_vec_pretty(&next).map_err(|_| IO_ERROR)?;
        if data.len() as u64 > MAX_JSON {
            return Err(IO_ERROR.to_owned());
        }
        atomic_write(&self.root.join(PRIMARY), &data).map_err(|_| IO_ERROR)?;
        self.settings.start_with_windows = enabled;
        Ok(())
    }

    fn try_open_in_place(dir: &Path) -> io::Result<Self> {
        if link(dir)? {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        fs::create_dir_all(dir)?;
        let root = dir.canonicalize()?;
        let mut existing = None;
        for attempt in 0..3 {
            match load(&root) {
                Ok(v) => {
                    existing = v;
                    break;
                }
                Err(_) if attempt < 2 => std::thread::sleep(Duration::from_millis(25)),
                Err(e) => return Err(e),
            }
        }
        if let Some((mut settings, recovered)) = existing {
            if recovered
                && root.join(BACKUP).is_file()
                && read_opt(&root.join(BACKUP), MAX_JSON)?
                    .as_deref()
                    .and_then(Settings::parse)
                    .is_some()
            {
                let _ = persist(&root, &settings);
            }
            let mut migrated = false;
            for role in ROLES {
                if settings.paths(role).1.is_empty() && !settings.paths(role).0.is_empty() {
                    if let Ok(Some(bytes)) = read_asset(&root, &settings, role, true) {
                        if let Ok(name) = install(&root, &bytes) {
                            let orig = settings.paths(role).0.to_owned();
                            settings.set_paths(role, orig, name);
                            migrated = true;
                        }
                    }
                }
            }
            if migrated {
                let _ = persist(&root, &settings);
            }
            return Ok(Self {
                settings,
                first_run: false,
                root,
            });
        }
        let settings = Settings::default();
        persist(&root, &settings)?;
        Ok(Self {
            settings,
            first_run: true,
            root,
        })
    }
}

#[cfg(test)]
mod tests;
