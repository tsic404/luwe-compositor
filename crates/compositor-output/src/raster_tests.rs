use super::*;
use std::collections::BTreeMap;
use std::sync::Arc;

use compositor_core::{
    BufferInfo, FrameSources, Point, SessionModel, SourceImage, SourcePixels, SurfaceId,
};

const WIDTH: u32 = 16;
const HEIGHT: u32 = 8;
const STRIDE: u32 = WIDTH * 4;

fn add_window(model: &mut SessionModel, point: Point) -> (SurfaceId, compositor_core::WindowId) {
    let client = model.begin_client(1, 1000);
    let surface = model.create_surface(client).expect("surface");
    let window = model
        .create_window(surface, None, Some("app".to_string()))
        .expect("window");
    model.ack_window_configure(window).expect("configure");
    model
        .attach_buffer(
            surface,
            Some(BufferInfo {
                width: 6,
                height: 4,
                stride: 24,
                format: 1,
            }),
        )
        .expect("buffer");
    model.commit_surface(surface).expect("commit");
    model.place_window(window, point).expect("place");
    (surface, window)
}

#[derive(Default)]
struct Sources {
    images: BTreeMap<SurfaceId, SourceImage>,
}

impl Sources {
    fn pattern(model: &SessionModel) -> Self {
        let mut sources = Sources::default();
        for surface in model.surfaces() {
            let Some(buffer) = surface.buffer else {
                continue;
            };
            let stride = buffer.width * 4;
            let mut pixels = vec![0u8; (stride * buffer.height) as usize];
            for y in 0..buffer.height {
                for x in 0..buffer.width {
                    let offset = (y * stride + x * 4) as usize;
                    let colour = 0xff00_0000u32 | (y << 8) | x;
                    pixels[offset..offset + 4].copy_from_slice(&colour.to_le_bytes());
                }
            }
            sources.images.insert(
                surface.id,
                SourceImage {
                    revision: surface.revision,
                    width: buffer.width,
                    height: buffer.height,
                    stride,
                    format: 1,
                    pixels: pixels.into(),
                },
            );
        }
        sources
    }

    fn with_format(mut self, format: u32) -> Self {
        for image in self.images.values_mut() {
            image.format = format;
        }
        self
    }

    fn without_sources() -> Self {
        Sources::default()
    }
}

impl FrameSources for Sources {
    fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
        let image = self.images.get(&surface)?;
        if image.revision != revision {
            return None;
        }
        Some(SourcePixels {
            width: image.width,
            height: image.height,
            stride: image.stride,
            format: image.format,
            valid: Rect::new(0, 0, image.width as i32, image.height as i32),
            bytes: &image.pixels,
        })
    }
}

fn pixel(pixels: &[u8], x: u32, y: u32) -> u32 {
    let offset = (y * STRIDE + x * 4) as usize;
    u32::from_le_bytes(pixels[offset..offset + 4].try_into().expect("pixel"))
}

#[test]
fn the_background_covers_every_uncovered_pixel() {
    let model = SessionModel::new(1);
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    compose(
        &mut pixels,
        WIDTH,
        HEIGHT,
        STRIDE,
        &model,
        &Sources::default(),
    )
    .expect("compose");
    for y in 0..HEIGHT {
        for x in 0..WIDTH {
            assert_eq!(pixel(&pixels, x, y), BACKGROUND, "({x},{y})");
        }
    }
}

#[test]
fn known_source_pixels_map_to_the_window_origin() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(2, 1));
    let sources = Sources::pattern(&model);
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &sources).expect("compose");
    assert_eq!(pixel(&pixels, 2, 1), 0xff00_0000);
    assert_eq!(pixel(&pixels, 3, 2), 0xff00_0101);
    assert_eq!(pixel(&pixels, 7, 4), 0xff00_0305);
    assert_eq!(pixel(&pixels, 0, 0), BACKGROUND);
    assert_eq!(pixel(&pixels, 8, 5), BACKGROUND);
}

#[test]
fn a_premultiplied_argb_source_is_composited_over_an_opaque_target() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(0, 0));
    let mut sources = Sources::pattern(&model);
    let surface = model.surfaces()[0].id;
    let image = sources.images.get_mut(&surface).expect("image");
    image.format = 0;
    // Premultiplied: alpha 0x80, channels at or below the alpha.
    // 0xAARRGGBB = alpha 0x80, R 0x40, G 0x20, B 0x10.
    Arc::make_mut(&mut image.pixels)[0..4].copy_from_slice(&0x80_40_20_10u32.to_le_bytes());
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &sources).expect("compose");
    // Background 0x1b1e24: out = src + dst * (255 - alpha) / 255.
    assert_eq!(pixel(&pixels, 0, 0), 0xff_4d_2f_22);
}

#[test]
fn a_transparent_source_pixel_leaves_the_background_intact() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(0, 0));
    let mut sources = Sources::pattern(&model);
    let surface = model.surfaces()[0].id;
    let image = sources.images.get_mut(&surface).expect("image");
    image.format = 0;
    Arc::make_mut(&mut image.pixels)[0..4].copy_from_slice(&0u32.to_le_bytes());
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &sources).expect("compose");
    assert_eq!(pixel(&pixels, 0, 0), BACKGROUND);
    assert_eq!(pixel(&pixels, 0, 0) >> 24, 0xff);
}

#[test]
fn a_later_window_paints_over_an_earlier_one() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(0, 0));
    add_window(&mut model, Point::new(2, 0));
    let sources = Sources::pattern(&model);
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &sources).expect("compose");
    // The second window starts at (2,0) and covers the first there.
    assert_eq!(pixel(&pixels, 2, 0), 0xff00_0000);
    assert_eq!(pixel(&pixels, 0, 0), 0xff00_0000);
}

#[test]
fn a_window_outside_the_output_is_clipped() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(-4, -2));
    let sources = Sources::pattern(&model);
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &sources).expect("compose");
    // Window-local (4,2) lands on output (0,0).
    assert_eq!(pixel(&pixels, 0, 0), 0xff00_0204);
    assert_eq!(pixel(&pixels, 1, 1), 0xff00_0305);
    assert_eq!(pixel(&pixels, 2, 2), BACKGROUND);
}

#[test]
fn a_window_without_captured_pixels_is_refused() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(0, 0));
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    assert!(matches!(
        compose(
            &mut pixels,
            WIDTH,
            HEIGHT,
            STRIDE,
            &model,
            &Sources::without_sources()
        ),
        Err(RasterError::MissingSource(_))
    ));
}

#[test]
fn a_scaled_surface_is_refused() {
    let mut model = SessionModel::new(1);
    let (surface, _) = add_window(&mut model, Point::new(0, 0));
    model.set_buffer_scale(surface, 2).expect("scale");
    model.commit_surface(surface).expect("commit");
    let sources = Sources::pattern(&model);
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    assert!(matches!(
        compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &sources),
        Err(RasterError::UnsupportedSurface(_))
    ));
}

#[test]
fn an_unknown_source_format_or_short_image_is_refused() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(0, 0));
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    assert_eq!(
        compose(
            &mut pixels,
            WIDTH,
            HEIGHT,
            STRIDE,
            &model,
            &Sources::pattern(&model).with_format(9)
        ),
        Err(RasterError::UnsupportedFormat)
    );

    let mut tiny = Sources::pattern(&model);
    let surface = model.surfaces()[0].id;
    tiny.images.get_mut(&surface).expect("image").pixels =
        Arc::from(vec![0u8; 4].into_boxed_slice());
    assert_eq!(
        compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &tiny),
        Err(RasterError::UnsupportedFormat)
    );
}

#[test]
fn a_short_buffer_or_stride_is_refused() {
    let model = SessionModel::new(1);
    let mut short = vec![0u8; 4];
    assert_eq!(
        compose(
            &mut short,
            WIDTH,
            HEIGHT,
            STRIDE,
            &model,
            &Sources::default()
        ),
        Err(RasterError::BufferTooSmall)
    );
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    assert_eq!(
        compose(&mut pixels, WIDTH, HEIGHT, 4, &model, &Sources::default()),
        Err(RasterError::StrideTooSmall)
    );
}

#[test]
fn a_source_that_only_covers_part_of_the_visible_window_refuses_the_frame() {
    let mut model = SessionModel::new(1);
    add_window(&mut model, Point::new(10, 2));
    let surface = model.surfaces()[0].id;
    let full = Sources::pattern(&model);

    struct Narrow<'a> {
        inner: &'a Sources,
        surface: SurfaceId,
        valid: Rect,
    }
    impl FrameSources for Narrow<'_> {
        fn source(&self, surface: SurfaceId, revision: u64) -> Option<SourcePixels<'_>> {
            let source = self.inner.source(surface, revision)?;
            if surface != self.surface {
                return Some(source);
            }
            Some(SourcePixels {
                valid: self.valid,
                ..source
            })
        }
    }
    let narrow = Narrow {
        inner: &full,
        surface,
        valid: Rect::new(0, 0, 4, 4),
    };
    let mut pixels = vec![0u8; (STRIDE * HEIGHT) as usize];
    assert_eq!(
        compose(&mut pixels, WIDTH, HEIGHT, STRIDE, &model, &narrow),
        Err(RasterError::SourceOutsideValid(surface))
    );
}
