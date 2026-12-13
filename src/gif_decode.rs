use std::fs::File;
use std::io::{self, BufReader, Read};
use std::num::NonZeroU64;
use std::path::Path;
use std::time::Instant;

use gif::{ColorOutput, DecodeOptions, DisposalMethod, MemoryLimit};

use crate::scale::Resampler;

pub const MAX_CANVAS_DIM: u32 = 8192;
pub const MAX_CANVAS_PIXELS: usize = 16_777_216; // 4096x4096 (64 MiB scratch RGBA)
pub const MAX_CACHE_BYTES: usize = 512 * 1024 * 1024; // 512 MiB display-sized cache bound
pub const MAX_FRAMES: usize = 4096;

#[derive(Debug)]
pub enum DecodeError {
    Io(io::Error),
    Rejected(String),
}

impl From<io::Error> for DecodeError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

pub struct ScaledFrame {
    pub bgra: Vec<u8>,
    pub delay_ms: u32,
}

pub struct DecodedAnimation {
    pub orig_width: u32,
    pub orig_height: u32,
    pub width: u32,
    pub height: u32,
    pub frames: Vec<ScaledFrame>,
    pub first_ms: f64,
    pub decode_ms: f64,
}

pub fn normalize_delay_ms(delay_cs: u16) -> u32 {
    let ms = delay_cs as u32 * 10;
    if ms <= 10 {
        100
    } else {
        ms
    }
}

pub fn target_dimensions(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    let h = target_h.max(1);
    let w = ((src_w as f64 * h as f64 / src_h.max(1) as f64).round() as u32).max(1);
    (w, h)
}

pub fn fnv1a64_rgba(rgba: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x00000100000001b3;
    let mut hash = OFFSET_BASIS;
    for px in rgba.as_chunks::<4>().0 {
        let bytes = if px[3] == 0 {
            [0u8, 0, 0, 0]
        } else {
            [px[0], px[1], px[2], px[3]]
        };
        for b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(PRIME);
        }
    }
    hash
}

#[derive(Debug, Clone, Copy)]
enum AfterSkip {
    BlockStart { last_was_complete_image: bool },
    ImageLzwMinCode,
    SubBlockLen { is_image: bool },
}

#[derive(Debug, Clone, Copy)]
enum ParseState {
    Header(u8),
    Lsd { pos: u8, gct_bytes: usize },
    SkipBytes { remaining: usize, next: AfterSkip },
    BlockStart { last_was_complete_image: bool },
    ImageDesc { pos: u8, lct_bytes: usize },
    ImageLzwMinCode,
    ExtLabel,
    SubBlockLen { is_image: bool },
    TrailerSeen,
    Invalid,
}

/// Streaming GIF reader adapter that structurally tracks GIF blocks and
/// synthesizes a single `0x3B` trailer on EOF if and only if the stream ended
/// immediately after a complete image data sub-block terminator (`0x00`).
pub(crate) struct GifTrailerReader<R: Read> {
    inner: R,
    state: ParseState,
    emitted_trailer: bool,
}

impl<R: Read> GifTrailerReader<R> {
    pub(crate) fn new(inner: R) -> Self {
        Self {
            inner,
            state: ParseState::Header(0),
            emitted_trailer: false,
        }
    }

    fn feed(&mut self, chunk: &[u8]) {
        let mut i = 0;
        while i < chunk.len() {
            match self.state {
                ParseState::TrailerSeen | ParseState::Invalid => return,
                ParseState::SkipBytes {
                    mut remaining,
                    next,
                } => {
                    let skip = remaining.min(chunk.len() - i);
                    remaining -= skip;
                    i += skip;
                    if remaining == 0 {
                        self.state = match next {
                            AfterSkip::BlockStart {
                                last_was_complete_image,
                            } => ParseState::BlockStart {
                                last_was_complete_image,
                            },
                            AfterSkip::ImageLzwMinCode => ParseState::ImageLzwMinCode,
                            AfterSkip::SubBlockLen { is_image } => {
                                ParseState::SubBlockLen { is_image }
                            }
                        };
                    } else {
                        self.state = ParseState::SkipBytes { remaining, next };
                    }
                }
                ParseState::Header(pos) => {
                    let b = chunk[i];
                    i += 1;
                    let valid = match pos {
                        0 => b == b'G',
                        1 => b == b'I',
                        2 => b == b'F',
                        3 => b == b'8',
                        4 => b == b'7' || b == b'9',
                        5 => b == b'a',
                        _ => false,
                    };
                    if !valid {
                        self.state = ParseState::Invalid;
                    } else if pos == 5 {
                        self.state = ParseState::Lsd {
                            pos: 0,
                            gct_bytes: 0,
                        };
                    } else {
                        self.state = ParseState::Header(pos + 1);
                    }
                }
                ParseState::Lsd { pos, mut gct_bytes } => {
                    let b = chunk[i];
                    i += 1;
                    if pos == 4 && (b & 0x80) != 0 {
                        gct_bytes = 3usize << ((b & 0x07) + 1);
                    }
                    if pos == 6 {
                        if gct_bytes > 0 {
                            self.state = ParseState::SkipBytes {
                                remaining: gct_bytes,
                                next: AfterSkip::BlockStart {
                                    last_was_complete_image: false,
                                },
                            };
                        } else {
                            self.state = ParseState::BlockStart {
                                last_was_complete_image: false,
                            };
                        }
                    } else {
                        self.state = ParseState::Lsd {
                            pos: pos + 1,
                            gct_bytes,
                        };
                    }
                }
                ParseState::BlockStart { .. } => {
                    let b = chunk[i];
                    i += 1;
                    self.state = match b {
                        0x2C => ParseState::ImageDesc {
                            pos: 0,
                            lct_bytes: 0,
                        },
                        0x21 => ParseState::ExtLabel,
                        0x3B => ParseState::TrailerSeen,
                        _ => ParseState::Invalid,
                    };
                }
                ParseState::ImageDesc { pos, mut lct_bytes } => {
                    let b = chunk[i];
                    i += 1;
                    if pos == 8 {
                        if (b & 0x80) != 0 {
                            lct_bytes = 3usize << ((b & 0x07) + 1);
                        }
                        if lct_bytes > 0 {
                            self.state = ParseState::SkipBytes {
                                remaining: lct_bytes,
                                next: AfterSkip::ImageLzwMinCode,
                            };
                        } else {
                            self.state = ParseState::ImageLzwMinCode;
                        }
                    } else {
                        self.state = ParseState::ImageDesc {
                            pos: pos + 1,
                            lct_bytes,
                        };
                    }
                }
                ParseState::ImageLzwMinCode => {
                    i += 1;
                    self.state = ParseState::SubBlockLen { is_image: true };
                }
                ParseState::ExtLabel => {
                    i += 1;
                    self.state = ParseState::SubBlockLen { is_image: false };
                }
                ParseState::SubBlockLen { is_image } => {
                    let b = chunk[i];
                    i += 1;
                    if b == 0 {
                        self.state = ParseState::BlockStart {
                            last_was_complete_image: is_image,
                        };
                    } else {
                        self.state = ParseState::SkipBytes {
                            remaining: b as usize,
                            next: AfterSkip::SubBlockLen { is_image },
                        };
                    }
                }
            }
        }
    }
}

impl<R: Read> Read for GifTrailerReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.feed(&buf[..n]);
            return Ok(n);
        }
        if !self.emitted_trailer
            && matches!(
                self.state,
                ParseState::BlockStart {
                    last_was_complete_image: true
                }
            )
        {
            self.emitted_trailer = true;
            self.state = ParseState::TrailerSeen;
            buf[0] = 0x3B;
            return Ok(1);
        }
        Ok(0)
    }
}

fn open_decoder<R: Read>(
    reader: R,
) -> Result<gif::Decoder<BufReader<GifTrailerReader<R>>>, DecodeError> {
    let reader = BufReader::new(GifTrailerReader::new(reader));
    let mut opts = DecodeOptions::new();
    opts.set_color_output(ColorOutput::RGBA);
    opts.set_memory_limit(MemoryLimit::Bytes(
        NonZeroU64::new(64 * 1024 * 1024).unwrap(),
    ));
    opts.read_info(reader)
        .map_err(|e| DecodeError::Rejected(format!("gif header error: {e}")))
}

fn validate_canvas(w: u16, h: u16) -> Result<(usize, usize), DecodeError> {
    let wu = w as u32;
    let hu = h as u32;
    if wu == 0 || hu == 0 {
        return Err(DecodeError::Rejected("zero canvas dimension".to_string()));
    }
    if wu > MAX_CANVAS_DIM || hu > MAX_CANVAS_DIM {
        return Err(DecodeError::Rejected(
            "canvas dimension exceeds limit".to_string(),
        ));
    }
    let pixels = (wu as usize)
        .checked_mul(hu as usize)
        .ok_or_else(|| DecodeError::Rejected("canvas size overflow".to_string()))?;
    if pixels > MAX_CANVAS_PIXELS {
        return Err(DecodeError::Rejected(
            "canvas pixel count exceeds limit".to_string(),
        ));
    }
    Ok((wu as usize, hu as usize))
}

struct SubRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

fn clipped_rect(
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    canvas_w: usize,
    canvas_h: usize,
) -> SubRect {
    let x0 = (left as usize).min(canvas_w);
    let y0 = (top as usize).min(canvas_h);
    let x1 = (left as usize).saturating_add(width as usize).min(canvas_w);
    let y1 = (top as usize).saturating_add(height as usize).min(canvas_h);
    SubRect { x0, y0, x1, y1 }
}

fn save_subrect(canvas: &[u8], canvas_w: usize, rect: &SubRect, backup: &mut Vec<u8>) {
    backup.clear();
    let row_bytes = rect.x1.saturating_sub(rect.x0) * 4;
    if row_bytes == 0 || rect.y1 <= rect.y0 {
        return;
    }
    backup.reserve(row_bytes * (rect.y1 - rect.y0));
    for y in rect.y0..rect.y1 {
        let start = (y * canvas_w + rect.x0) * 4;
        backup.extend_from_slice(&canvas[start..start + row_bytes]);
    }
}

fn restore_subrect(canvas: &mut [u8], canvas_w: usize, rect: &SubRect, backup: &[u8]) {
    let row_bytes = rect.x1.saturating_sub(rect.x0) * 4;
    if row_bytes == 0 || rect.y1 <= rect.y0 {
        return;
    }
    let mut off = 0;
    for y in rect.y0..rect.y1 {
        let start = (y * canvas_w + rect.x0) * 4;
        canvas[start..start + row_bytes].copy_from_slice(&backup[off..off + row_bytes]);
        off += row_bytes;
    }
}

fn clear_subrect(canvas: &mut [u8], canvas_w: usize, rect: &SubRect) {
    let row_bytes = rect.x1.saturating_sub(rect.x0) * 4;
    if row_bytes == 0 || rect.y1 <= rect.y0 {
        return;
    }
    for y in rect.y0..rect.y1 {
        let start = (y * canvas_w + rect.x0) * 4;
        canvas[start..start + row_bytes].fill(0);
    }
}

fn composite_frame(
    canvas: &mut [u8],
    canvas_w: usize,
    frame_buf: &[u8],
    frame_w: usize,
    left: usize,
    top: usize,
    rect: &SubRect,
) {
    if rect.x1 <= rect.x0 || rect.y1 <= rect.y0 || frame_w == 0 {
        return;
    }
    for y in rect.y0..rect.y1 {
        let fy = y - top;
        let f_row_start = fy * frame_w;
        let c_row_start = y * canvas_w;
        for x in rect.x0..rect.x1 {
            let fx = x - left;
            let fi = (f_row_start + fx) * 4;
            if fi + 4 > frame_buf.len() {
                continue;
            }
            let a = frame_buf[fi + 3];
            if a != 0 {
                let ci = (c_row_start + x) * 4;
                canvas[ci..ci + 4].copy_from_slice(&frame_buf[fi..fi + 4]);
            }
        }
    }
}

pub fn decode_scaled(path: &Path, target_height: u32) -> Result<DecodedAnimation, DecodeError> {
    let start = Instant::now();
    let file = File::open(path)?;
    decode_scaled_inner(file, target_height, start, None, || false)
}

pub fn decode_scaled_reader<R: Read>(
    reader: R,
    target_height: u32,
) -> Result<DecodedAnimation, DecodeError> {
    decode_scaled_inner(reader, target_height, Instant::now(), None, || false)
}

pub(crate) fn decode_for_display(
    bytes: &[u8],
    height: u32,
    max_width: u32,
    cancel: impl Fn() -> bool,
) -> Result<DecodedAnimation, DecodeError> {
    decode_scaled_inner(bytes, height, Instant::now(), Some(max_width), cancel)
}

fn decode_scaled_inner<R: Read>(
    reader: R,
    target_height: u32,
    start: Instant,
    max_width: Option<u32>,
    cancelled: impl Fn() -> bool,
) -> Result<DecodedAnimation, DecodeError> {
    let mut decoder = open_decoder(reader)?;
    let (canvas_w, canvas_h) = validate_canvas(decoder.width(), decoder.height())?;
    let (dst_w, dst_h) = match max_width {
        Some(limit) => crate::motion::fit(canvas_w as f64 / canvas_h as f64, target_height, limit),
        None => target_dimensions(canvas_w as u32, canvas_h as u32, target_height),
    };
    if dst_w > MAX_CANVAS_DIM || (dst_w as usize) * canvas_h > MAX_CANVAS_PIXELS || cancelled() {
        return Err(DecodeError::Rejected(
            "display buffer limit or cancellation".into(),
        ));
    }
    let frame_bytes = (dst_w as usize)
        .checked_mul(dst_h as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| DecodeError::Rejected("scaled frame size overflow".to_string()))?;

    let mut canvas = vec![0u8; canvas_w * canvas_h * 4];
    let mut prev_backup: Vec<u8> = Vec::new();
    let mut resampler = Resampler::new(canvas_w, canvas_h, dst_w as usize, dst_h as usize);

    let mut frames: Vec<ScaledFrame> = Vec::new();
    let mut total_cache_bytes: usize = 0;
    let mut first_ms: Option<f64> = None;

    while let Some(frame) = decoder
        .read_next_frame()
        .map_err(|e| DecodeError::Rejected(format!("gif frame error: {e}")))?
    {
        if cancelled() {
            return Err(DecodeError::Rejected("superseded".into()));
        }
        if frames.len() >= MAX_FRAMES {
            return Err(DecodeError::Rejected(
                "frame count exceeds limit".to_string(),
            ));
        }
        total_cache_bytes = total_cache_bytes
            .checked_add(frame_bytes)
            .ok_or_else(|| DecodeError::Rejected("cache size overflow".to_string()))?;
        if total_cache_bytes > MAX_CACHE_BYTES {
            return Err(DecodeError::Rejected(
                "decoded cache exceeds memory limit".to_string(),
            ));
        }

        let rect = clipped_rect(
            frame.left,
            frame.top,
            frame.width,
            frame.height,
            canvas_w,
            canvas_h,
        );
        let dispose = frame.dispose;
        if dispose == DisposalMethod::Previous {
            save_subrect(&canvas, canvas_w, &rect, &mut prev_backup);
        }

        composite_frame(
            &mut canvas,
            canvas_w,
            &frame.buffer,
            frame.width as usize,
            frame.left as usize,
            frame.top as usize,
            &rect,
        );

        let bgra = resampler.resample_rgba_to_premul_bgra(&canvas);
        let delay_ms = normalize_delay_ms(frame.delay);
        frames.push(ScaledFrame { bgra, delay_ms });

        if first_ms.is_none() {
            first_ms = Some(start.elapsed().as_secs_f64() * 1000.0);
        }

        match dispose {
            DisposalMethod::Background => clear_subrect(&mut canvas, canvas_w, &rect),
            DisposalMethod::Previous => restore_subrect(&mut canvas, canvas_w, &rect, &prev_backup),
            DisposalMethod::Any | DisposalMethod::Keep => {}
        }
    }

    if frames.is_empty() {
        return Err(DecodeError::Rejected(
            "gif contains zero frames".to_string(),
        ));
    }

    let decode_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(DecodedAnimation {
        orig_width: canvas_w as u32,
        orig_height: canvas_h as u32,
        width: dst_w,
        height: dst_h,
        frames,
        first_ms: first_ms.unwrap_or(decode_ms),
        decode_ms,
    })
}

/// Second pass outside timed region: computes FNV-1a64 hashes over full original composited RGBA frames
/// without retaining full-size frames in memory.
pub fn compute_frame_hashes(path: &Path) -> Result<Vec<String>, DecodeError> {
    let file = File::open(path)?;
    compute_frame_hashes_reader(file)
}

pub fn compute_frame_hashes_reader<R: Read>(reader: R) -> Result<Vec<String>, DecodeError> {
    let mut decoder = open_decoder(reader)?;
    let (canvas_w, canvas_h) = validate_canvas(decoder.width(), decoder.height())?;
    let mut canvas = vec![0u8; canvas_w * canvas_h * 4];
    let mut prev_backup: Vec<u8> = Vec::new();
    let mut hashes: Vec<String> = Vec::new();

    while let Some(frame) = decoder
        .read_next_frame()
        .map_err(|e| DecodeError::Rejected(format!("gif frame error: {e}")))?
    {
        if hashes.len() >= MAX_FRAMES {
            return Err(DecodeError::Rejected(
                "frame count exceeds limit".to_string(),
            ));
        }

        let rect = clipped_rect(
            frame.left,
            frame.top,
            frame.width,
            frame.height,
            canvas_w,
            canvas_h,
        );
        let dispose = frame.dispose;
        if dispose == DisposalMethod::Previous {
            save_subrect(&canvas, canvas_w, &rect, &mut prev_backup);
        }

        composite_frame(
            &mut canvas,
            canvas_w,
            &frame.buffer,
            frame.width as usize,
            frame.left as usize,
            frame.top as usize,
            &rect,
        );

        hashes.push(format!("{:016x}", fnv1a64_rgba(&canvas)));

        match dispose {
            DisposalMethod::Background => clear_subrect(&mut canvas, canvas_w, &rect),
            DisposalMethod::Previous => restore_subrect(&mut canvas, canvas_w, &rect, &prev_backup),
            DisposalMethod::Any | DisposalMethod::Keep => {}
        }
    }

    if hashes.is_empty() {
        return Err(DecodeError::Rejected(
            "gif contains zero frames".to_string(),
        ));
    }

    Ok(hashes)
}
