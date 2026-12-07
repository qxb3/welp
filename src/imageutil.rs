//! Image decoding and "cover" geometry shared by both backends.
//!
//! A wallpaper never stretches. `cover_uv` computes the centre-cropped region of the
//! source image that fills the output with its aspect ratio intact; the GPU samples
//! exactly that region, the CPU path pre-scales the image to the output size once.

use std::path::Path;

/// Decoded 8-bit RGBA image, tightly packed, row-major.
#[derive(Clone)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl Image {
    pub fn new(width: u32, height: u32) -> Image {
        Image { width, height, rgba: vec![0u8; width as usize * height as usize * 4] }
    }

    #[inline]
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        let i = (y as usize * self.width as usize + x as usize) * 4;
        [self.rgba[i], self.rgba[i + 1], self.rgba[i + 2], self.rgba[i + 3]]
    }
}

/// Decode an image file into RGBA8.
pub fn load(path: &Path) -> Result<Image, String> {
    let decoded = image::open(path)
        .map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
    let rgba = decoded.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    if width == 0 || height == 0 {
        return Err(format!("{} is empty", path.display()));
    }
    Ok(Image { width, height, rgba: rgba.into_raw() })
}

/// A region of the source image, in normalised 0..1 texture coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UvRect {
    pub u0: f32,
    pub v0: f32,
    pub du: f32,
    pub dv: f32,
}

impl UvRect {
    pub const FULL: UvRect = UvRect { u0: 0.0, v0: 0.0, du: 1.0, dv: 1.0 };

    /// Centre-crop that fills `dst` while preserving the source aspect ratio.
    pub fn cover(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> UvRect {
        if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
            return UvRect::FULL;
        }
        let src_ar = src_w as f32 / src_h as f32;
        let dst_ar = dst_w as f32 / dst_h as f32;
        if src_ar > dst_ar {
            // Source is wider: crop horizontally.
            let du = dst_ar / src_ar;
            UvRect { u0: (1.0 - du) * 0.5, v0: 0.0, du, dv: 1.0 }
        } else {
            // Source is taller: crop vertically.
            let dv = src_ar / dst_ar;
            UvRect { u0: 0.0, v0: (1.0 - dv) * 0.5, du: 1.0, dv }
        }
    }
}

/// Bilinear sample in normalised coordinates, clamped at the edges.
///
/// uv maps to *pixel centres* (`u=0.5/w` is the middle of the first pixel), so a
/// sample taken at a pixel centre returns that pixel exactly: no half-pixel blur, and
/// endpoint frames can be reproduced bit for bit.
#[inline]
pub fn sample(rgba: &[u8], w: usize, h: usize, u: f32, v: f32) -> [u8; 4] {
    let x = (u.clamp(0.0, 1.0) * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
    let y = (v.clamp(0.0, 1.0) * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
    let x0 = x as usize; // x is clamped to >= 0, so truncation is floor
    let y0 = y as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);

    // 8-bit fixed-point weights: integer maths here is measurably faster than four
    // float multiply-adds plus a round() per channel.
    let fx = ((x - x0 as f32) * 256.0) as u32;
    let fy = ((y - y0 as f32) * 256.0) as u32;
    let ifx = 256 - fx;
    let ify = 256 - fy;

    let i00 = (y0 * w + x0) * 4;
    let i10 = (y0 * w + x1) * 4;
    let i01 = (y1 * w + x0) * 4;
    let i11 = (y1 * w + x1) * 4;

    let mut out = [0u8; 4];
    for c in 0..4 {
        let top = rgba[i00 + c] as u32 * ifx + rgba[i10 + c] as u32 * fx;
        let bot = rgba[i01 + c] as u32 * ifx + rgba[i11 + c] as u32 * fx;
        out[c] = ((top * ify + bot * fy + 0x8000) >> 16) as u8;
    }
    out
}

/// Resize with `cover` semantics, returning an image of exactly `dst_w`x`dst_h`.
///
/// This runs once per (wallpaper, output size) pair and is cached by the CPU backend.
pub fn resize_cover(img: &Image, dst_w: u32, dst_h: u32) -> Image {
    let mut out = Image::new(dst_w, dst_h);
    let crop = UvRect::cover(img.width, img.height, dst_w, dst_h);
    let mut i = 0;
    for y in 0..dst_h {
        let v = crop.v0 + (y as f32 + 0.5) / dst_h as f32 * crop.dv;
        for x in 0..dst_w {
            let u = crop.u0 + (x as f32 + 0.5) / dst_w as f32 * crop.du;
            let px = sample(&img.rgba, img.width as usize, img.height as usize, u, v);
            out.rgba[i..i + 4].copy_from_slice(&px);
            i += 4;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_preserves_aspect_ratio() {
        let cases = [
            (1920u32, 1080u32, 2560u32, 1440u32),
            (1080, 1920, 2560, 1440),
            (500, 500, 1920, 1080),
            (3840, 1200, 900, 1600),
        ];
        for (sw, sh, dw, dh) in cases {
            let r = UvRect::cover(sw, sh, dw, dh);
            assert!(r.du > 0.0 && r.du <= 1.0, "du out of range: {r:?}");
            assert!(r.dv > 0.0 && r.dv <= 1.0, "dv out of range: {r:?}");
            assert!(r.u0 + r.du <= 1.0001 && r.v0 + r.dv <= 1.0001, "crop escapes image: {r:?}");
            // The visible part of the source must have the destination aspect ratio.
            let visible_ar = (r.du * sw as f32) / (r.dv * sh as f32);
            let dst_ar = dw as f32 / dh as f32;
            assert!(
                (visible_ar - dst_ar).abs() < 1e-3,
                "{sw}x{sh} -> {dw}x{dh}: visible {visible_ar} vs dst {dst_ar}"
            );
        }
    }

    #[test]
    fn wide_source_is_cropped_horizontally() {
        let r = UvRect::cover(200, 100, 100, 100);
        assert_eq!(r.dv, 1.0);
        assert!((r.du - 0.5).abs() < 1e-6);
        assert!((r.u0 - 0.25).abs() < 1e-6);
    }

    #[test]
    fn tall_source_is_cropped_vertically() {
        let r = UvRect::cover(100, 200, 100, 100);
        assert_eq!(r.du, 1.0);
        assert!((r.dv - 0.5).abs() < 1e-6);
        assert!((r.v0 - 0.25).abs() < 1e-6);
    }

    #[test]
    fn resize_hits_exact_dimensions() {
        let img = Image { width: 2, height: 2, rgba: vec![10, 20, 30, 255, 40, 50, 60, 255, 70, 80, 90, 255, 100, 110, 120, 255] };
        for (w, h) in [(1u32, 1u32), (7, 3), (64, 64), (3, 100)] {
            let out = resize_cover(&img, w, h);
            assert_eq!((out.width, out.height), (w, h));
            assert_eq!(out.rgba.len(), w as usize * h as usize * 4);
            assert!(out.rgba.iter().any(|&b| b != 0));
        }
    }

    #[test]
    fn resize_of_solid_image_stays_solid() {
        let img = Image { width: 8, height: 8, rgba: [7u8, 8, 9, 255].repeat(64) };
        let out = resize_cover(&img, 33, 17);
        for px in out.rgba.chunks_exact(4) {
            assert_eq!(px, [7, 8, 9, 255]);
        }
    }

    #[test]
    fn sample_clamps_outside_bounds() {
        let img = Image { width: 2, height: 1, rgba: vec![0, 0, 0, 255, 255, 255, 255, 255] };
        assert_eq!(sample(&img.rgba, 2, 1, -5.0, 0.5), [0, 0, 0, 255]);
        assert_eq!(sample(&img.rgba, 2, 1, 5.0, 0.5), [255, 255, 255, 255]);
    }

    #[test]
    fn zero_sized_inputs_do_not_panic() {
        assert_eq!(UvRect::cover(0, 0, 10, 10), UvRect::FULL);
        assert_eq!(UvRect::cover(10, 10, 0, 10), UvRect::FULL);
    }
}
