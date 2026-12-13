/// High-quality separable premultiplied-alpha resampler (area/box downscale, bilinear upscale).
/// Converts straight RGBA source canvas directly into premultiplied BGRA display buffers.
pub struct Resampler {
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    x_taps: Vec<AxisTap>,
    y_taps: Vec<AxisTap>,
    scratch: Vec<[f32; 4]>,
}

struct AxisTap {
    start: usize,
    weights: Vec<f32>,
}

impl Resampler {
    pub fn new(src_w: usize, src_h: usize, dst_w: usize, dst_h: usize) -> Self {
        let x_taps = build_axis_taps(src_w, dst_w);
        let y_taps = build_axis_taps(src_h, dst_h);
        let scratch = vec![[0.0; 4]; dst_w * src_h];
        Self {
            src_w,
            src_h,
            dst_w,
            dst_h,
            x_taps,
            y_taps,
            scratch,
        }
    }

    pub fn resample_rgba_to_premul_bgra(&mut self, src_rgba: &[u8]) -> Vec<u8> {
        debug_assert_eq!(src_rgba.len(), self.src_w * self.src_h * 4);

        if self.src_w == self.dst_w && self.src_h == self.dst_h {
            let mut out = vec![0u8; self.dst_w * self.dst_h * 4];
            for (src_px, dst_px) in src_rgba
                .as_chunks::<4>()
                .0
                .iter()
                .zip(out.as_chunks_mut::<4>().0)
            {
                let a = src_px[3];
                if a == 0 {
                    dst_px.copy_from_slice(&[0, 0, 0, 0]);
                } else if a == 255 {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 255;
                } else {
                    let a16 = a as u16;
                    dst_px[0] = ((src_px[2] as u16 * a16 + 127) / 255) as u8;
                    dst_px[1] = ((src_px[1] as u16 * a16 + 127) / 255) as u8;
                    dst_px[2] = ((src_px[0] as u16 * a16 + 127) / 255) as u8;
                    dst_px[3] = a;
                }
            }
            return out;
        }

        // Pass 1: horizontal resample + straight RGBA -> premultiplied BGRA floats
        for y in 0..self.src_h {
            let src_row = &src_rgba[y * self.src_w * 4..(y + 1) * self.src_w * 4];
            let dst_row = &mut self.scratch[y * self.dst_w..(y + 1) * self.dst_w];
            for (dx, tap) in self.x_taps.iter().enumerate() {
                let mut acc = [0.0f32; 4];
                for (i, &w) in tap.weights.iter().enumerate() {
                    let sx = (tap.start + i) * 4;
                    let a = src_row[sx + 3];
                    if a == 0 {
                        continue;
                    }
                    if a == 255 {
                        acc[0] += src_row[sx + 2] as f32 * w;
                        acc[1] += src_row[sx + 1] as f32 * w;
                        acc[2] += src_row[sx] as f32 * w;
                        acc[3] += 255.0 * w;
                    } else {
                        let af = a as f32 * (1.0 / 255.0);
                        let aw = af * w;
                        acc[0] += src_row[sx + 2] as f32 * aw;
                        acc[1] += src_row[sx + 1] as f32 * aw;
                        acc[2] += src_row[sx] as f32 * aw;
                        acc[3] += a as f32 * w;
                    }
                }
                dst_row[dx] = acc;
            }
        }

        // Pass 2: vertical resample -> premultiplied BGRA u8 (clamped to <= alpha)
        let mut out = vec![0u8; self.dst_w * self.dst_h * 4];
        for (dy, tap) in self.y_taps.iter().enumerate() {
            let out_row = &mut out[dy * self.dst_w * 4..(dy + 1) * self.dst_w * 4];
            for dx in 0..self.dst_w {
                let mut acc = [0.0f32; 4];
                for (i, &w) in tap.weights.iter().enumerate() {
                    let px = self.scratch[(tap.start + i) * self.dst_w + dx];
                    acc[0] += px[0] * w;
                    acc[1] += px[1] * w;
                    acc[2] += px[2] * w;
                    acc[3] += px[3] * w;
                }
                let a = acc[3].round().clamp(0.0, 255.0) as u8;
                let a_max = a as f32;
                let b = acc[0].round().clamp(0.0, a_max) as u8;
                let g = acc[1].round().clamp(0.0, a_max) as u8;
                let r = acc[2].round().clamp(0.0, a_max) as u8;
                let idx = dx * 4;
                out_row[idx] = b;
                out_row[idx + 1] = g;
                out_row[idx + 2] = r;
                out_row[idx + 3] = a;
            }
        }

        out
    }
}

fn build_axis_taps(src: usize, dst: usize) -> Vec<AxisTap> {
    let mut taps = Vec::with_capacity(dst);
    let scale = src as f64 / dst as f64;

    if src > dst {
        // Area/box downsampling with exact fractional edge coverage
        for d in 0..dst {
            let left = d as f64 * scale;
            let right = (d + 1) as f64 * scale;
            let start = (left.floor() as usize).min(src - 1);
            let end = ((right.ceil() as usize).max(start + 1)).min(src);
            let mut weights = Vec::with_capacity(end - start);
            let mut sum = 0.0f64;
            for s in start..end {
                let s0 = s as f64;
                let s1 = (s + 1) as f64;
                let overlap = (right.min(s1) - left.max(s0)).max(0.0);
                weights.push(overlap as f32);
                sum += overlap;
            }
            if sum > 0.0 {
                let inv = (1.0 / sum) as f32;
                for w in &mut weights {
                    *w *= inv;
                }
            }
            taps.push(AxisTap { start, weights });
        }
    } else {
        // Bilinear interpolation for upscaling or 1:1
        for d in 0..dst {
            let center = (d as f64 + 0.5) * scale - 0.5;
            let clamped = center.clamp(0.0, (src - 1) as f64);
            let s0 = clamped.floor() as usize;
            let s1 = (s0 + 1).min(src - 1);
            let frac = (clamped - s0 as f64) as f32;
            if s0 == s1 || frac == 0.0 {
                taps.push(AxisTap {
                    start: s0,
                    weights: vec![1.0],
                });
            } else {
                taps.push(AxisTap {
                    start: s0,
                    weights: vec![1.0 - frac, frac],
                });
            }
        }
    }
    taps
}

pub fn mirror_bgra_horizontal(src: &[u8], dst: &mut [u8], width: usize, height: usize) {
    debug_assert_eq!(src.len(), width * height * 4);
    debug_assert_eq!(dst.len(), width * height * 4);
    let stride = width * 4;
    for y in 0..height {
        let s_row = &src[y * stride..(y + 1) * stride];
        let d_row = &mut dst[y * stride..(y + 1) * stride];
        for x in 0..width {
            let si = x * 4;
            let di = (width - 1 - x) * 4;
            d_row[di..di + 4].copy_from_slice(&s_row[si..si + 4]);
        }
    }
}
