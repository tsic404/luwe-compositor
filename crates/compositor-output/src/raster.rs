//! CPU composition of the visible window tree into one complete Domain image.
//!
//! Every mapped window is blitted from the source pixels its client committed
//! for the current surface revision, in stacking order and clipped to its
//! geometry and the output. A window whose pixels were not captured, whose
//! format the CPU path cannot translate, or whose surface is scaled or rotated
//! refuses the frame instead of painting a stand-in: a submitted Domain image
//! must be the actual current content in a format the descriptor truthfully
//! describes.

use compositor_core::{FrameSources, Rect, SessionModel, SurfaceId, Transform};
use thiserror::Error;

/// Desktop background colour where no window covers the output, in `0xAARRGGBB`
/// order stored little-endian. The Domain image is opaque.
pub const BACKGROUND: u32 = 0xff_1b_1e_24;
const FORMAT_ARGB8888: u32 = 0;
const FORMAT_XRGB8888: u32 = 1;
const BYTES_PER_PIXEL: u32 = 4;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RasterError {
    #[error("pixel buffer is shorter than the declared stride and height")]
    BufferTooSmall,
    #[error("stride is smaller than one row of pixels")]
    StrideTooSmall,
    #[error("surface {0:?} has no captured pixels for its committed revision")]
    MissingSource(SurfaceId),
    #[error("surface {0:?} is scaled or rotated and the CPU path cannot translate it")]
    UnsupportedSurface(SurfaceId),
    #[error("source image format is not supported by the CPU path")]
    UnsupportedFormat,
    #[error("source image is smaller than the window geometry")]
    SourceTooSmall,
    #[error("source {0:?} does not cover the part of the window this output shows")]
    SourceOutsideValid(SurfaceId),
}

/// Blend the committed source pixels of every mapped window into a complete
/// output-sized image.
pub fn compose(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    stride: u32,
    model: &SessionModel,
    sources: &dyn FrameSources,
) -> Result<(), RasterError> {
    check_buffer(pixels, width, height, stride)?;
    fill_background(pixels, height, stride);

    for window_id in model.stacking_order() {
        let Some(window) = model.window(*window_id) else {
            continue;
        };
        if !window.mapped {
            continue;
        }
        // A window fully outside the output contributes no pixels; it must not
        // block the frame by lacking a source.
        let geometry = window.geometry;
        let clip_left = geometry.x.max(0) as i64;
        let clip_top = geometry.y.max(0) as i64;
        let clip_right = (geometry.x as i64 + geometry.width as i64).clamp(0, i64::from(width));
        let clip_bottom = (geometry.y as i64 + geometry.height as i64).clamp(0, i64::from(height));
        if clip_right <= clip_left || clip_bottom <= clip_top {
            continue;
        }
        let Some(surface) = model.surface(window.surface) else {
            continue;
        };
        if surface.scale != 1 || surface.transform != Transform::Normal {
            return Err(RasterError::UnsupportedSurface(surface.id));
        }
        let source = sources
            .source(surface.id, surface.revision)
            .ok_or(RasterError::MissingSource(surface.id))?;
        if source.format != FORMAT_ARGB8888 && source.format != FORMAT_XRGB8888 {
            return Err(RasterError::UnsupportedFormat);
        }
        if source.width == 0
            || source.height == 0
            || source.stride < source.width.saturating_mul(BYTES_PER_PIXEL)
        {
            return Err(RasterError::UnsupportedFormat);
        }
        let source_len = u64::from(source.stride)
            .checked_mul(u64::from(source.height))
            .ok_or(RasterError::UnsupportedFormat)?;
        if (source.bytes.len() as u64) < source_len {
            return Err(RasterError::UnsupportedFormat);
        }
        if window.geometry.width > 0
            && window.geometry.height > 0
            && (window.geometry.width as u32 > source.width
                || window.geometry.height as u32 > source.height)
        {
            return Err(RasterError::SourceTooSmall);
        }
        // The source may only vouch for part of the window. Paint exactly the
        // part this output shows, and refuse instead of inventing the rest.
        let valid_right = i64::from(source.valid.x) + i64::from(source.valid.width);
        let valid_bottom = i64::from(source.valid.y) + i64::from(source.valid.height);
        let local_left = clip_left - i64::from(geometry.x);
        let local_top = clip_top - i64::from(geometry.y);
        let local_right = clip_right - i64::from(geometry.x);
        let local_bottom = clip_bottom - i64::from(geometry.y);
        if local_left < i64::from(source.valid.x)
            || local_top < i64::from(source.valid.y)
            || local_right > valid_right
            || local_bottom > valid_bottom
        {
            return Err(RasterError::SourceOutsideValid(surface.id));
        }
        blit_window(pixels, width, height, stride, window.geometry, source);
    }
    Ok(())
}

fn check_buffer(pixels: &[u8], width: u32, height: u32, stride: u32) -> Result<(), RasterError> {
    let row = u64::from(width) * u64::from(BYTES_PER_PIXEL);
    if u64::from(stride) < row {
        return Err(RasterError::StrideTooSmall);
    }
    if (pixels.len() as u64) < u64::from(stride) * u64::from(height) {
        return Err(RasterError::BufferTooSmall);
    }
    Ok(())
}

fn fill_background(pixels: &mut [u8], height: u32, stride: u32) {
    for y in 0..height {
        let start = y as usize * stride as usize;
        let end = start + stride as usize;
        for pixel in pixels[start..end].chunks_exact_mut(4) {
            pixel.copy_from_slice(&BACKGROUND.to_le_bytes());
        }
    }
}

fn blit_window(
    pixels: &mut [u8],
    width: u32,
    height: u32,
    stride: u32,
    geometry: Rect,
    source: compositor_core::SourcePixels<'_>,
) {
    let left = geometry.x.max(0) as u32;
    let top = geometry.y.max(0) as u32;
    let right = (geometry.x as i64 + geometry.width as i64).clamp(0, i64::from(width)) as u32;
    let bottom = (geometry.y as i64 + geometry.height as i64).clamp(0, i64::from(height)) as u32;
    if right <= left || bottom <= top {
        return;
    }
    for y in top..bottom {
        let source_y = (y as i64 - geometry.y as i64) as u32;
        for x in left..right {
            let source_x = (x as i64 - geometry.x as i64) as u32;
            let source_offset = source_y as usize * source.stride as usize
                + source_x as usize * BYTES_PER_PIXEL as usize;
            let source_pixel = &source.bytes[source_offset..source_offset + 4];
            let target_offset = y as usize * stride as usize + x as usize * 4;
            let target_pixel = &mut pixels[target_offset..target_offset + 4];
            if source.format == FORMAT_XRGB8888 {
                target_pixel.copy_from_slice(source_pixel);
                target_pixel[3] = 0xff;
                continue;
            }
            // `wl_shm` ARGB is premultiplied, and the target image is opaque:
            // source-over is `src + dst * (1 - alpha)` on the colour channels,
            // with the target alpha staying fully opaque.
            let alpha = u32::from(source_pixel[3]);
            if alpha == 0xff {
                target_pixel.copy_from_slice(source_pixel);
                target_pixel[3] = 0xff;
            } else if alpha != 0 {
                for channel in 0..3 {
                    let source_value = u32::from(source_pixel[channel]);
                    let target_value = u32::from(target_pixel[channel]);
                    let blended = source_value + (target_value * (255 - alpha) + 127) / 255;
                    target_pixel[channel] = blended.min(255) as u8;
                }
                target_pixel[3] = 0xff;
            }
        }
    }
}

#[cfg(test)]
#[path = "raster_tests.rs"]
mod tests;
