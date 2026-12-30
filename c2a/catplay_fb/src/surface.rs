use std::mem;

use crate::{Canvas, DirtyRect, FontPixelSink, RasterCanvas, RasterError};
use catplay_cache::{ReclaimableVec, ReclaimableVecBuilder, ReclaimableVecError};
use catplay_raster::RasterLayout;

enum Backing {
    Owned(Vec<u32>),
    // Keep the original allocation layout for deallocation. Only aligned,
    // complete RGBA pixels may enter this variant via Surface::from_rgba.
    Rgba(Vec<u8>),
    Reclaimable(ReclaimableVecBuilder),
}

impl Backing {
    fn pixels(&self) -> &[u32] {
        let bytes = match self {
            Self::Owned(words) => return words,
            Self::Rgba(bytes) => bytes.as_slice(),
            Self::Reclaimable(builder) => builder.as_slice(),
        };
        // SAFETY: Both byte backings are aligned and initialized, with a
        // whole number of pixels. Builders cannot be discarded before build.
        unsafe { std::slice::from_raw_parts(bytes.as_ptr().cast(), bytes.len() / 4) }
    }
    fn pixels_mut(&mut self) -> &mut [u32] {
        let (ptr, len) = match self {
            Self::Owned(words) => return words,
            Self::Rgba(bytes) => (bytes.as_mut_ptr(), bytes.len()),
            Self::Reclaimable(builder) => (builder.as_mut_ptr(), builder.len()),
        };
        // SAFETY: same invariants as pixels(), with exclusive access.
        unsafe { std::slice::from_raw_parts_mut(ptr.cast(), len / 4) }
    }
}

pub struct Surface {
    backing: Backing,
    stride: usize,
    pub img_bytes: usize,
    pub img_u32s: usize,
    pub width: i32,
    pub height: i32,
    pub pen_color: u32,
    pub dirty: DirtyRect,
}

pub struct ReclaimableSurface {
    backing: ReclaimableVec,
    layout: RasterLayout,
    pub img_bytes: usize,
    pub img_u32s: usize,
    pub width: i32,
    pub height: i32,
}

/// A source that can be copied without exposing discardable memory as a slice.
/// Use Surface::blit_checked to validate both before and after the copy.
pub trait SurfaceSource {
    fn copy_pixels_to(&self, destination: &mut RasterCanvas<'_>, x: u32, y: u32, w: u32, h: u32);
    fn width(&self) -> i32;
    fn height(&self) -> i32;
    fn validate_pixels(&self) -> Result<(), ReclaimableVecError> {
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SurfaceError {
    #[error("reclaimable backing error: {0}")]
    Reclaimable(#[from] ReclaimableVecError),
    #[error("invalid surface: {0}")]
    Raster(#[from] RasterError),
    #[error("surface is not backed by reclaimable storage")]
    NotReclaimable,
}

impl Surface {
    pub fn new(width: i32, height: i32) -> Self {
        let layout = RasterLayout::new(width, height, width.max(0) as usize).expect("invalid surface dimensions");
        Self::with_backing(width, height, layout, Backing::Owned(vec![0; layout.pixel_count()]))
    }

    pub fn new_reclaimable(width: i32, height: i32) -> Result<Self, SurfaceError> {
        let layout = RasterLayout::new(width, height, width.max(0) as usize)?;
        let mut builder = ReclaimableVecBuilder::with_capacity(layout.pixel_count() * 4)?;
        builder.set_len(layout.pixel_count() * 4)?;
        Ok(Self::with_backing(width, height, layout, Backing::Reclaimable(builder)))
    }

    fn with_backing(width: i32, height: i32, layout: RasterLayout, backing: Backing) -> Self {
        Self {
            backing,
            stride: layout.stride(),
            img_bytes: layout.pixel_count() * 4,
            img_u32s: layout.pixel_count(),
            width,
            height,
            pen_color: 0,
            dirty: DirtyRect::default(),
        }
    }

    pub(crate) fn from_rgba(width: i32, height: i32, rgba: Vec<u8>) -> Option<Self> {
        let layout = RasterLayout::new(width, height, width.max(0) as usize).ok()?;
        if rgba.len() != layout.pixel_count() * 4 {
            return None;
        }
        let backing = if rgba.as_ptr().cast::<u32>().is_aligned() {
            Backing::Rgba(rgba)
        } else {
            // A byte allocator need only guarantee byte alignment.
            Backing::Owned(
                rgba.as_chunks::<4>()
                    .0
                    .iter()
                    .copied()
                    .map(u32::from_ne_bytes)
                    .collect(),
            )
        };
        Some(Self::with_backing(width, height, layout, backing))
    }

    pub fn resized(&self, w: u32, h: u32) -> Surface {
        let (width, height) = (w as i32, h as i32);
        if w == 0 || h == 0 || self.width == 0 || self.height == 0 {
            return Self::new(width, height);
        }
        if self.width == width && self.height == height {
            let layout = RasterLayout::new(width, height, w as usize).expect("invalid surface dimensions");
            let pixels = self.backing.pixels();
            let mut out = Vec::with_capacity(layout.pixel_count());
            for y in 0..height as usize {
                out.extend_from_slice(&pixels[y * self.stride..y * self.stride + width as usize]);
            }
            return Self::with_backing(width, height, layout, Backing::Owned(out));
        }

        let layout = RasterLayout::new(width, height, w as usize).expect("invalid surface dimensions");
        let src_w = self.width as usize;
        let src_h = self.height as usize;
        let pixels = self.backing.pixels();

        let x_ratio = src_w as f32 / w as f32;
        let y_ratio = src_h as f32 / h as f32;
        let max_sx = (src_w - 1) as f32;
        let max_sy = (src_h - 1) as f32;

        // Precompute horizontal bilinear coordinates & weights (fixed-point 0..256).
        let x_map: Vec<(usize, usize, u32)> = (0..w)
            .map(|dx| {
                let fx = ((dx as f32 + 0.5) * x_ratio - 0.5).clamp(0.0, max_sx);
                let x0 = fx.floor() as usize;
                let x1 = (x0 + 1).min(src_w - 1);
                let wx = ((fx - x0 as f32) * 256.0).round() as u32;
                (x0, x1, wx)
            })
            .collect();

        let mut out = Vec::with_capacity(layout.pixel_count());
        for dy in 0..h {
            let fy = ((dy as f32 + 0.5) * y_ratio - 0.5).clamp(0.0, max_sy);
            let y0 = fy.floor() as usize;
            let y1 = (y0 + 1).min(src_h - 1);
            let wy = ((fy - y0 as f32) * 256.0).round() as u32;
            let inv_wy = 256 - wy;

            let row0 = &pixels[y0 * self.stride..y0 * self.stride + src_w];
            let row1 = &pixels[y1 * self.stride..y1 * self.stride + src_w];

            for &(x0, x1, wx) in &x_map {
                let inv_wx = 256 - wx;
                let p00 = row0[x0].to_le_bytes();
                let p10 = row0[x1].to_le_bytes();
                let p01 = row1[x0].to_le_bytes();
                let p11 = row1[x1].to_le_bytes();

                let mut rgba = [0u8; 4];
                for c in 0..4 {
                    let top = p00[c] as u32 * inv_wx + p10[c] as u32 * wx;
                    let bot = p01[c] as u32 * inv_wx + p11[c] as u32 * wx;
                    rgba[c] = ((top * inv_wy + bot * wy + 32768) >> 16) as u8;
                }
                out.push(u32::from_le_bytes(rgba));
            }
        }
        Self::with_backing(width, height, layout, Backing::Owned(out))
    }

    pub fn into_reclaimable(self) -> Result<ReclaimableSurface, SurfaceError> {
        let layout = RasterLayout::new(self.width, self.height, self.stride)?.check_buffer(self.backing.pixels().len())?;
        let Backing::Reclaimable(backing) = self.backing else {
            return Err(SurfaceError::NotReclaimable);
        };
        Ok(ReclaimableSurface {
            backing: backing.build()?,
            layout,
            img_bytes: layout.pixel_count() * 4,
            img_u32s: layout.pixel_count(),
            width: self.width,
            height: self.height,
        })
    }

    pub fn canvas(&mut self) -> RasterCanvas<'_> {
        RasterCanvas::new(self.backing.pixels_mut(), self.width, self.height, self.stride).expect("invalid surface layout")
    }

    /// CRC failure after copying leaves destination contents unspecified; callers
    /// must discard that draw. Validation does not pin reclaimable source pages.
    pub fn blit_checked<S: SurfaceSource>(&mut self, other: &S, x: u32, y: u32, w: u32, h: u32) -> Result<(), ReclaimableVecError> {
        other.validate_pixels()?;
        other.copy_pixels_to(&mut self.canvas(), x, y, w, h);
        other.validate_pixels()
    }

    pub fn set_pen_color(&mut self, argb: u32) {
        self.pen_color = argb;
    }
    pub fn add_dirty(&mut self, dirty: DirtyRect) {
        self.dirty.merge(dirty)
    }
    pub fn take_dirty(&mut self) -> DirtyRect {
        mem::take(&mut self.dirty)
    }
}

impl SurfaceSource for Surface {
    fn copy_pixels_to(&self, dst: &mut RasterCanvas<'_>, x: u32, y: u32, w: u32, h: u32) {
        dst.blit_region(self, 0, 0, x, y, w, h);
    }
    fn width(&self) -> i32 {
        self.width
    }
    fn height(&self) -> i32 {
        self.height
    }
}

impl SurfaceSource for ReclaimableSurface {
    fn copy_pixels_to(&self, dst: &mut RasterCanvas<'_>, x: u32, y: u32, w: u32, h: u32) {
        // No Rust reference to immutable, discardable storage is created. The
        // private layout remains valid even if public metadata is edited.
        unsafe {
            dst.copy_from_raw(self.backing.as_ptr().cast(), self.layout, 0, 0, x, y, w, h);
        }
    }
    fn width(&self) -> i32 {
        self.width
    }
    fn height(&self) -> i32 {
        self.height
    }
    fn validate_pixels(&self) -> Result<(), ReclaimableVecError> {
        self.validate()
    }
}

impl Canvas for Surface {
    fn width(&self) -> i32 {
        self.width
    }
    fn height(&self) -> i32 {
        self.height
    }
    fn stride(&self) -> usize {
        self.stride
    }
    fn img_bytes(&self) -> usize {
        self.backing.pixels().len() * 4
    }
    fn img_u32s(&self) -> usize {
        self.backing.pixels().len()
    }
    fn rgba(&self) -> &[u8] {
        let words = self.backing.pixels();
        unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), words.len() * 4) }
    }
    fn rgba_u32(&self) -> &[u32] {
        self.backing.pixels()
    }
    fn as_rgba(&mut self) -> &mut [u8] {
        self.canvas().into_rgba()
    }
    fn as_rgba_u32(&mut self) -> &mut [u32] {
        self.canvas().into_rgba_u32()
    }
    fn fill(&mut self, rgba: u32) {
        self.canvas().fill(rgba);
    }
    fn blit_region<C: Canvas>(&mut self, other: &C, sx: u32, sy: u32, dx: u32, dy: u32, w: u32, h: u32) {
        self.canvas().blit_region(other, sx, sy, dx, dy, w, h);
    }
}

impl ReclaimableSurface {
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.img_bytes
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.img_bytes == 0
    }

    pub fn copy_rgba_to_vec(&self) -> Result<Vec<u8>, ReclaimableVecError> {
        self.backing.copy_to_vec()
    }

    pub fn validate(&self) -> Result<(), ReclaimableVecError> {
        self.backing.validate()
    }
}

impl Surface {
    /// Blends an RGBA (`0xRRGGBBAA`) pixel with extra coverage (0..=255) onto the surface.
    #[inline(always)]
    pub fn blend_rgba_pixel(&mut self, x: i32, y: i32, rgba: u32, coverage: u8) -> bool {
        if x < 0 || y < 0 || coverage == 0 {
            return false;
        }
        let sr = ((rgba >> 24) & 0xFF) as u32;
        let sg = ((rgba >> 16) & 0xFF) as u32;
        let sb = ((rgba >> 8) & 0xFF) as u32;
        let sa = (((rgba & 0xFF) as u32) * (coverage as u32) + 127) / 255;
        if sa == 0 {
            return false;
        }
        if let Some(dst) = Canvas::get_pixel(self, x as usize, y as usize) {
            *dst = blend_rgba_bytes(*dst, sr, sg, sb, sa);
            return true;
        }
        false
    }

    pub fn fill_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, radius: f32, rgba: u32) {
        if w <= 0 || h <= 0 {
            return;
        }
        let r = radius.max(0.0).min((w.min(h) as f32) * 0.5);
        let x0 = x.max(0);
        let y0 = y.max(0);
        let x1 = (x + w).min(self.width);
        let y1 = (y + h).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let hx = w as f32 * 0.5 - r;
        let hy = h as f32 * 0.5 - r;

        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - hy;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - hx;
                let dist = if dx > 0.0 && dy > 0.0 {
                    (dx * dx + dy * dy).sqrt() - r
                } else {
                    dx.max(dy) - r
                };
                if dist <= -0.5 {
                    self.blend_rgba_pixel(px, py, rgba, 255);
                } else if dist < 0.5 {
                    let cov = ((0.5 - dist) * 255.0).clamp(0.0, 255.0) as u8;
                    self.blend_rgba_pixel(px, py, rgba, cov);
                }
            }
        }
        self.add_dirty(DirtyRect {
            x: x0 as u32,
            y: y0 as u32,
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        });
    }

    pub fn stroke_rounded_rect(&mut self, x: i32, y: i32, w: i32, h: i32, radius: f32, thickness: f32, rgba: u32) {
        if w <= 0 || h <= 0 || thickness <= 0.0 {
            return;
        }
        let r = radius.max(0.0).min((w.min(h) as f32) * 0.5);
        let pad = (thickness.ceil() as i32) + 1;
        let x0 = (x - pad).max(0);
        let y0 = (y - pad).max(0);
        let x1 = (x + w + pad).min(self.width);
        let y1 = (y + h + pad).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        let cx = x as f32 + w as f32 * 0.5;
        let cy = y as f32 + h as f32 * 0.5;
        let hx = w as f32 * 0.5 - r;
        let hy = h as f32 * 0.5 - r;
        let half_t = thickness * 0.5;

        for py in y0..y1 {
            let dy = (py as f32 + 0.5 - cy).abs() - hy;
            for px in x0..x1 {
                let dx = (px as f32 + 0.5 - cx).abs() - hx;
                let outer_dist = if dx > 0.0 && dy > 0.0 {
                    (dx * dx + dy * dy).sqrt() - r
                } else {
                    dx.max(dy) - r
                };
                // Stroke centered on outer_dist == -half_t (inside edge of rect)
                let band_dist = (outer_dist + half_t).abs() - half_t;
                if band_dist <= -0.5 {
                    self.blend_rgba_pixel(px, py, rgba, 255);
                } else if band_dist < 0.5 {
                    let cov = ((0.5 - band_dist) * 255.0).clamp(0.0, 255.0) as u8;
                    self.blend_rgba_pixel(px, py, rgba, cov);
                }
            }
        }
        self.add_dirty(DirtyRect {
            x: x0 as u32,
            y: y0 as u32,
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        });
    }

    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, rgba: u32) {
        if radius <= 0.0 {
            return;
        }
        let x0 = ((cx - radius - 1.0).floor() as i32).max(0);
        let y0 = ((cy - radius - 1.0).floor() as i32).max(0);
        let x1 = ((cx + radius + 1.0).ceil() as i32).min(self.width);
        let y1 = ((cy + radius + 1.0).ceil() as i32).min(self.height);
        if x0 >= x1 || y0 >= y1 {
            return;
        }
        for py in y0..y1 {
            let dy = py as f32 + 0.5 - cy;
            for px in x0..x1 {
                let dx = px as f32 + 0.5 - cx;
                let dist = (dx * dx + dy * dy).sqrt() - radius;
                if dist <= -0.5 {
                    self.blend_rgba_pixel(px, py, rgba, 255);
                } else if dist < 0.5 {
                    let cov = ((0.5 - dist) * 255.0).clamp(0.0, 255.0) as u8;
                    self.blend_rgba_pixel(px, py, rgba, cov);
                }
            }
        }
        self.add_dirty(DirtyRect {
            x: x0 as u32,
            y: y0 as u32,
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        });
    }
}

impl FontPixelSink for Surface {
    fn blend_pixel(&mut self, x: i32, y: i32, coverage: u8) -> bool {
        self.blend_rgba_pixel(x, y, self.pen_color, coverage)
    }
}

#[inline(always)]
pub const fn argb(a: u8, r: u8, g: u8, b: u8) -> u32 {
    ((a as u32) << 24) | ((r as u32) << 16) | ((g as u32) << 8) | (b as u32)
}

#[inline(always)]
fn blend_rgba_bytes(dst: u32, sr: u32, sg: u32, sb: u32, sa: u32) -> u32 {
    if sa == 0 {
        return dst;
    }
    if sa == 255 {
        return u32::from_le_bytes([sr as u8, sg as u8, sb as u8, 255]);
    }
    let inv = 255 - sa;
    let [dr, dg, db, da] = dst.to_le_bytes();
    let r = (sr * sa + dr as u32 * inv + 127) / 255;
    let g = (sg * sa + dg as u32 * inv + 127) / 255;
    let b = (sb * sa + db as u32 * inv + 127) / 255;
    let a = sa + (da as u32 * inv + 127) / 255;
    u32::from_le_bytes([r as u8, g as u8, b as u8, a.min(255) as u8])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_bytes_keep_allocation_and_allow_word_writes() {
        let bytes = vec![1, 2, 3, 4, 5, 6, 7, 8];
        let ptr = bytes.as_ptr();
        let mut surface = Surface::from_rgba(2, 1, bytes).unwrap();
        if ptr.cast::<u32>().is_aligned() {
            assert_eq!(surface.rgba().as_ptr(), ptr);
        }
        assert_eq!(surface.rgba_u32()[0], u32::from_ne_bytes([1, 2, 3, 4]));
        surface.as_rgba_u32()[1] = u32::from_ne_bytes([9, 10, 11, 12]);
        assert_eq!(surface.rgba(), &[1, 2, 3, 4, 9, 10, 11, 12]);
        assert!(Surface::from_rgba(2, 1, vec![0; 7]).is_none());
        assert!(Surface::from_rgba(2, 1, vec![0; 9]).is_none());
    }

    #[test]
    fn reclaimable_surface_copies_pixels_out_with_crc_check() {
        let mut surface = Surface::new_reclaimable(2, 1).unwrap();
        Canvas::as_rgba(&mut surface).copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);

        let surface = surface.into_reclaimable().unwrap();

        assert_eq!(surface.copy_rgba_to_vec().unwrap(), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn reclaimable_surface_can_be_blitted_as_source() {
        let mut source = Surface::new_reclaimable(1, 1).unwrap();
        Canvas::as_rgba(&mut source).copy_from_slice(&[11, 22, 33, 44]);
        let source = source.into_reclaimable().unwrap();

        let mut dst = Surface::new(1, 1);
        dst.blit_checked(&source, 0, 0, 1, 1).unwrap();

        assert_eq!(Canvas::as_rgba(&mut dst), &[11, 22, 33, 44]);
    }
    #[test]
    fn corrupt_reclaimable_source_is_rejected_before_destination_changes() {
        let mut src = Surface::new_reclaimable(1, 1).unwrap();
        src.as_rgba_u32()[0] = 123;
        let src = src.into_reclaimable().unwrap();
        unsafe {
            src.backing.as_ptr().cast_mut().write(0);
        }
        let mut dst = Surface::new(1, 1);
        dst.as_rgba_u32()[0] = 456;
        assert!(matches!(dst.blit_checked(&src, 0, 0, 1, 1), Err(ReclaimableVecError::Gone)));
        assert_eq!(dst.rgba_u32(), &[456]);
    }

    #[test]
    fn source_corruption_after_copy_is_reported() {
        struct CorruptAfterCopy(ReclaimableSurface);
        impl SurfaceSource for CorruptAfterCopy {
            fn width(&self) -> i32 {
                self.0.width
            }
            fn height(&self) -> i32 {
                self.0.height
            }
            fn validate_pixels(&self) -> Result<(), ReclaimableVecError> {
                self.0.validate()
            }
            fn copy_pixels_to(&self, dst: &mut RasterCanvas<'_>, x: u32, y: u32, w: u32, h: u32) {
                self.0.copy_pixels_to(dst, x, y, w, h);
                unsafe {
                    self.0.backing.as_ptr().cast_mut().write(0);
                }
            }
        }
        let mut src = Surface::new_reclaimable(1, 1).unwrap();
        src.as_rgba_u32()[0] = 123;
        let src = CorruptAfterCopy(src.into_reclaimable().unwrap());
        let mut dst = Surface::new(1, 1);
        assert!(matches!(dst.blit_checked(&src, 0, 0, 1, 1), Err(ReclaimableVecError::Gone)));
        assert_eq!(dst.rgba_u32(), &[123]);
    }

    #[test]
    fn font_pixels_outside_right_edge_do_not_wrap() {
        let mut dst = Surface::new(2, 2);
        dst.set_pen_color(0xffffffff);
        assert!(!dst.blend_pixel(2, 0, 255));
        assert_eq!(dst.rgba_u32(), &[0; 4]);
        assert!(dst.blend_pixel(1, 1, 255));
        assert_eq!(dst.rgba_u32(), &[0, 0, 0, 0xffffffff]);
    }
    #[test]
    fn font_blend_uses_rgba_byte_order() {
        let mut dst = Surface::new(1, 1);
        // Existing pixel in RGBA byte order: R=0x20, G=0x40, B=0x60, A=0x80
        dst.as_rgba_u32()[0] = u32::from_le_bytes([0x20, 0x40, 0x60, 0x80]);
        // Pen color in 0xRRGGBBAA format: R=0x40, G=0x20, B=0x10, A=0xFF
        dst.set_pen_color(0x402010ff);
        assert!(dst.blend_pixel(0, 0, 128));
        // sa = (255*128 + 127)/255 = 128, inv = 127
        // r = (64*128 + 32*127 + 127)/255 = 48 (0x30)
        // g = (32*128 + 64*127 + 127)/255 = 48 (0x30)
        // b = (16*128 + 96*127 + 127)/255 = 56 (0x38)
        // a = 128 + (128*127 + 127)/255 = 192 (0xC0)
        assert_eq!(dst.rgba(), &[0x30, 0x30, 0x38, 0xc0]);
    }
}
