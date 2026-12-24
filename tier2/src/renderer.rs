//! Tier 2 in-process renderer.
//!
//! Implements [`InProcessRenderer`] for extended formats that tier 1 cannot
//! handle natively: HEIC/AVIF, EXR/HDR, video, SVG, and documents.
//!
//! # How the HTTP connection is used
//!
//! The renderer receives `&mut dyn RenderCook`.  Calling `cook.take_reader()`
//! moves the paged `HttpBuffer` out as a
//! `Box<dyn ReadSeek + Send>`.  This reader is passed directly into
//! `spawn_blocking` where libav's `AVIOContext` callbacks pull bytes through
//! the paged cache on-demand - no full-file drain, no clone, no second request.
//!
//! For common raster formats (JPEG, PNG, …) the image crate still needs all
//! bytes, but the bytes arrive through the same streaming reader path; they
//! are collected via `read_to_end` inside the blocking task rather than being
//! drained in the async context before spawning.

use std::future::Future;
use std::io::Cursor;
use std::pin::Pin;
use std::sync::Arc;

use image::{DynamicImage, imageops};
use tier1::InProcessRenderer;
use tier1::ReadSeek;
use tier1::RenderCook;
use tier1::dispatch::Handler;
use tier1::media::FileKind;
use tier1::renderer::{RenderOutput, apply_render_output};
use tier1::spec::ThumbnailConfig;

/// Emit a debug message only when raw logs are enabled (TBR_LOG=full).
macro_rules! tbr_debug {
    ($($arg:tt)*) => {
        if tier1::ux::show_raw_logs() {
            eprintln!($($arg)*);
        }
    };
}

//  Renderer

pub struct Tier2Renderer;

impl Tier2Renderer {
    pub fn new() -> Self {
        Self
    }
    pub fn shared() -> Arc<Self> {
        Arc::new(Self)
    }
}

impl Default for Tier2Renderer {
    fn default() -> Self {
        Self
    }
}

impl InProcessRenderer for Tier2Renderer {
    fn render<'a>(
        &'a self,
        cook: &'a mut dyn RenderCook,
    ) -> Pin<Box<dyn Future<Output = bool> + Send + 'a>> {
        Box::pin(async move {
            let kind = cook.media_kind();
            let ext = cook.media_extension().unwrap_or("?").to_string();
            let content_length = cook.content_length();
            tbr_debug!("[tier2] render: kind={kind:?}  ext={ext}  content_length={content_length:?}");

            match kind {
                Some(FileKind::Image) => {
                    if tier1::dispatch::handles(&ext, 2, Handler::Exr)
                        || tier1::dispatch::handles(&ext, 2, Handler::Dds)
                    {
                        return render_sparse_image(cook, &ext).await;
                    }
                    if is_extra_image(&ext) {
                        return render_extra_image(cook, &ext).await;
                    }
                    // Formats tier2's libav can't decode - return false
                    // immediately so tier3's oiiotool / ffmpeg CLI can
                    // take over without the reader being consumed.
                    if !tier2_handles_image(&ext) {
                        tbr_debug!("[tier2] unsupported image format {ext} - deferring to higher tier");
                        return false;
                    }
                    // Early-exit for arithmetic JPEGs: libav's mjpeg decoder
                    // does not support SOF9/SOF10.
                    if is_jpeg_format(&ext) && is_arithmetic_peek(cook) {
                        tbr_debug!("[tier2] arithmetic JPEG detected - deferring to higher tier");
                        return false;
                    }
                    render_image(cook, &ext, content_length).await
                }
                Some(FileKind::Video) => render_video(cook, &ext, content_length).await,
                Some(FileKind::Vector) => render_vector(cook, &ext, content_length).await,
                //       FileKind::Document → pdfium first page
                _ => false,
            }
        })
    }
}

//  Image decode

fn is_extra_image(ext: &str) -> bool {
    tier1::dispatch::handles(ext, 2, Handler::ImageExtras)
}

async fn render_extra_image(cook: &mut dyn RenderCook, ext: &str) -> bool {
    let (reader, counter) = match cook.take_sparse_reader() {
        Some(reader) => reader,
        None => {
            let Some(bytes) = fetch_url(cook.input_url()).await else {
                cook.fail_cook("image-extras fetch failed");
                return true;
            };
            cook.set_bytes_consumed(bytes.len() as u64);
            (Box::new(Cursor::new(bytes)) as Box<dyn ReadSeek + Send>, None)
        }
    };
    let extension = ext.to_owned();
    let result = tokio::task::spawn_blocking(move || crate::image_extras::decode(reader, &extension))
        .await
        .ok()
        .flatten();
    if let Some(counter) = counter {
        cook.set_bytes_consumed(counter.load(std::sync::atomic::Ordering::Relaxed));
    }
    match result {
        Some(image) => {
            let mut properties = serde_json::json!({"width": image.width(), "height": image.height()});
            if matches!(ext, "ora" | "otb" | "pcx" | "sgi" | "wbmp" | "xbm" | "xpm") {
                properties["lossless"] = 1.into();
            }
            if matches!(ext, "otb" | "wbmp" | "xbm") {
                properties["alpha"] = 0.into();
            }
            apply_render_output(
                cook,
                RenderOutput {
                    image,
                    renderer: Some("image_extras".into()),
                    codec: Some(ext.into()),
                    video_seek_secs: None,
                    properties: Some(properties),
                },
            );
            true
        }
        None => {
            cook.note("image-extras decoder could not render this image");
            false
        }
    }
}

async fn render_sparse_image(cook: &mut dyn RenderCook, ext: &str) -> bool {
    let name = if ext == "exr" { "EXR" } else { "DDS" };
    let (reader, counter) = match cook.take_sparse_reader() {
        Some(reader) => reader,
        None => {
            let Some(bytes) = fetch_url(cook.input_url()).await else {
                cook.fail_cook(&format!("{name} fetch failed"));
                return true;
            };
            cook.set_bytes_consumed(bytes.len() as u64);
            (Box::new(Cursor::new(bytes)) as Box<dyn ReadSeek + Send>, None)
        }
    };
    let result = tokio::task::spawn_blocking(move || match name {
        "EXR" => crate::exr::decode(reader),
        _ => crate::dds::decode(reader),
    })
    .await
    .ok()
    .flatten();
    if let Some(counter) = counter {
        cook.set_bytes_consumed(counter.load(std::sync::atomic::Ordering::Relaxed));
    }
    match result {
        Some(output) => {
            apply_render_output(cook, output);
            true
        }
        None => {
            if ext == "exr" {
                cook.fail_cook("EXR decoder could not render this image");
                true
            } else {
                cook.note(&format!("{name} decoder could not render this image"));
                false
            }
        }
    }
}

/// Returns `true` for formats decoded by the `image` crate rather than libav.
///
/// This is a tier-2 *preference*, not a capability, so it stays an explicit
/// list: PNG because the image crate handles interlacing better than libav
/// (otherwise within 10%), TGA because libav cannot open it from a pipe -
/// the static build has the decoder but no demuxer and TGA has no magic
/// bytes to probe.  Other `image_crate` rows in the manifest are tier-1
/// routes and say nothing about how tier 2 should decode.
fn is_image_crate_format(ext: &str) -> bool {
    matches!(ext, "png" | "tga")
}

/// Returns `true` for image formats tier2 can render in-process.
///
/// Asks the dispatch manifest: every format registered as an image at tier 1
/// or 2 has a decoder here.  Formats handled earlier in `render` (EXR, DDS,
/// the image-extras set) also answer `true`, which is accurate - tier 2 does
/// handle them, just not through this path.
fn tier2_handles_image(ext: &str) -> bool {
    tier1::dispatch::handles_image(ext, 2)
}

/// Returns `true` for TIFF-based camera raw formats.
///
/// These formats embed a JPEG preview inside a SubIFD that can be extracted
/// with a few small range requests, avoiding a full raw-sensor download.
/// The manifest owns the list, so a raw format added there is extractable here.
fn is_raw_format(ext: &str) -> bool {
    tier1::dispatch::handles(ext, 2, Handler::RawPreview)
}

/// Returns `true` for JPEG XL - decoded by the pure-Rust `jxl-oxide` crate.
fn is_jxl_format(ext: &str) -> bool {
    tier1::dispatch::handles(ext, 2, Handler::JxlOxide)
}

/// Returns `true` for JPEG - decoded by libav, with arithmetic-coding
/// detection so tier 3 can take over for unsupported variants.
fn is_jpeg_format(ext: &str) -> bool {
    matches!(ext, "jpeg" | "jpg")
}

/// Returns `true` for SVG - rendered by the pure-Rust `resvg` crate.
fn is_svg_format(ext: &str) -> bool {
    tier1::dispatch::handles(ext, 2, Handler::Resvg)
}

/// Peek at the already-cached first page of a JPEG to detect arithmetic
/// coding.  Uses [`RenderCook::peek_bytes`] so the reader is not consumed.
///
/// Returns `true` if an arithmetic SOF marker (0xC9 or 0xCA) is found.
fn is_arithmetic_peek(cook: &dyn RenderCook) -> bool {
    let Some(buf) = cook.peek_bytes(512) else {
        return false;
    };
    if buf.len() < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return false; // not JPEG
    }
    let mut i = 2;
    while i + 3 < buf.len() {
        if buf[i] == 0xFF {
            match buf[i + 1] {
                0x00 | 0xFF => {
                    i += 1;
                    continue;
                }
                0xC9 | 0xCA => return true,
                0xDA => break,
                _ => {
                    let seg_len = ((buf[i + 2] as usize) << 8) | (buf[i + 3] as usize);
                    i += 2 + seg_len;
                    continue;
                }
            }
        }
        i += 1;
    }
    false
}

/// Peek at the first bytes of a JPEG stream to detect arithmetic coding.
///
/// Arithmetic-coded JPEGs use SOF9 (0xC9) or SOF10 (0xCA) markers.  Libav's
/// built-in mjpeg decoder does not support these - it returns
/// "unsupported coding type (c9)".  When detected, tier 2 returns false
/// so the cook can fall back to tier 3's GraphicsMagick backend.
///
/// Returns `true` if arithmetic coding is detected.
fn detect_arithmetic_jpeg(reader: &mut dyn ReadSeek) -> bool {
    use std::io::SeekFrom;

    let mut buf = [0u8; 512];
    let n = reader.read(&mut buf).unwrap_or(0);
    // Always seek back - caller continues from the start regardless.
    let _ = reader.seek(SeekFrom::Start(0));

    if n < 4 || buf[0] != 0xFF || buf[1] != 0xD8 {
        return false; // not JPEG
    }

    let mut i = 2; // skip SOI
    while i + 3 < n {
        if buf[i] == 0xFF {
            let marker = buf[i + 1];
            match marker {
                0x00 | 0xFF => {
                    i += 1;
                    continue;
                } // stuffed byte or padding
                0xC9 | 0xCA => return true, // SOF9/SOF10 = arithmetic
                0xDA => break,              // SOS - scan data follows
                _ => {
                    // Segment with a length field - skip past it.
                    let seg_len = ((buf[i + 2] as usize) << 8) | (buf[i + 3] as usize);
                    i += 2 + seg_len;
                    continue;
                }
            }
        }
        i += 1;
    }
    false
}

//  JPEG XL decode

/// Decode a JPEG XL image via the `jxl-oxide` crate.
///
/// Streams the source directly into `jxl-oxide`: it parses and decodes frames
/// as bytes arrive, overlapping network reads with decode work.
/// Returns `Some(RenderOutput)` on success, `None` on decode error.
fn decode_jxl(reader: &mut dyn ReadSeek) -> Option<RenderOutput> {
    use jxl_oxide::JxlImage;

    let t_total = std::time::Instant::now();
    let t_read = std::time::Instant::now();
    let image = JxlImage::builder().read(reader).ok()?;
    let (width, height) = (image.width(), image.height());
    tbr_debug!("[jxl] read+parse {width}x{height} in {:?}", t_read.elapsed());

    let t_render = std::time::Instant::now();
    let render = image.render_frame(0).ok()?;
    tbr_debug!("[jxl] render_frame in {:?}", t_render.elapsed());

    let t_convert = std::time::Instant::now();
    let t_fb = std::time::Instant::now();
    let fb = render.image_all_channels();
    tbr_debug!("[jxl] framebuffer in {:?}", t_fb.elapsed());
    let t_u8 = std::time::Instant::now();
    let channels = fb.channels();
    let buf = fb.buf();

    let img: DynamicImage = match channels {
        1 => {
            let gray: Vec<u8> = buf.iter().map(|&v| (v.clamp(0.0, 1.0) * 255.0) as u8).collect();
            DynamicImage::ImageLuma8(image::GrayImage::from_raw(width, height, gray)?)
        }
        3 => {
            let rgb: Vec<u8> = buf.iter().map(|&v| (v.clamp(0.0, 1.0) * 255.0) as u8).collect();
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(width, height, rgb)?)
        }
        _ => {
            // 4 channels (RGBA) or more - just take first 3
            let rgb: Vec<u8> = buf
                .chunks(channels)
                .flat_map(|px| px.iter().take(3).map(|&v| (v.clamp(0.0, 1.0) * 255.0) as u8))
                .collect();
            DynamicImage::ImageRgb8(image::RgbImage::from_raw(width, height, rgb)?)
        }
    };

    let depth = channels as u32 * 8;
    tbr_debug!("[jxl] f32->u8 in {:?}", t_u8.elapsed());
    let cfg = ThumbnailConfig::CANONICAL;
    let t_pre = std::time::Instant::now();
    let img = pre_scale(img, cfg.exact_width, cfg.exact_height);
    tbr_debug!("[jxl] pre_scale in {:?}", t_pre.elapsed());
    tbr_debug!("[jxl] convert+prescale in {:?}", t_convert.elapsed());
    tbr_debug!("[jxl] total in {:?}", t_total.elapsed());

    Some(RenderOutput {
        image: img,
        renderer: Some("jxl_oxide".into()),
        codec: None,
        video_seek_secs: None,
        properties: Some(serde_json::json!({ "width": width, "height": height, "bpp": depth })),
    })
}

//  SVG render

/// Render an SVG to a raster image via the `resvg` crate.
///
/// We rasterise at 500×400 (2× the canonical thumbnail) with default
/// quality settings (anti-aliasing on) so the downstream deliver step
/// has enough pixel data for a clean downscale to 250×200.
fn render_svg(reader: &mut dyn ReadSeek) -> Option<RenderOutput> {
    let mut svg_str = String::new();
    reader.read_to_string(&mut svg_str).ok()?;

    let tree = resvg::usvg::Tree::from_str(
        &svg_str, &resvg::usvg::Options::default(), &resvg::usvg::Resolvers::default(),
    ).ok()?;
    let svg_size = tree.size();
    let (svg_w, svg_h) = (svg_size.width() as f64, svg_size.height() as f64);
    if svg_w <= 0.0 || svg_h <= 0.0 {
        return None;
    }

    // Render at 500×400 - fit the SVG inside, preserving aspect ratio.
    const RENDER_W: u32 = 500;
    const RENDER_H: u32 = 400;
    let scale = (RENDER_W as f64 / svg_w).min(RENDER_H as f64 / svg_h).min(1.0);
    let rw = (svg_w * scale).ceil() as u32;
    let rh = (svg_h * scale).ceil() as u32;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(rw, rh)?;
    let transform = resvg::usvg::Transform::from_scale(scale as f32, scale as f32);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let rgba = pixmap.take();
    let img = DynamicImage::ImageRgba8(image::RgbaImage::from_raw(rw, rh, rgba)?);
    let (src_w, src_h) = (svg_w.ceil() as u32, svg_h.ceil() as u32);

    Some(RenderOutput {
        image: img,
        renderer: Some("resvg".into()),
        codec: None,
        video_seek_secs: None,
        properties: Some(serde_json::json!({ "width": src_w, "height": src_h })),
    })
}

/// Render the first face's shaped "Tt" on a transparent canonical-size canvas.
fn render_font(reader: &mut dyn ReadSeek) -> Result<RenderOutput, String> {
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).map_err(|e| format!("font read failed: {e}"))?;

    let bytes = Arc::new(bytes);
    let mut fontdb = resvg::usvg::fontdb::Database::new();
    let ids = fontdb.load_font_source(resvg::usvg::fontdb::Source::Binary(bytes.clone()));
    let face = ids.first().and_then(|&id| fontdb.face(id))
        .ok_or("font has no readable faces")?;
    let font = SpecimenFont(resvg::usvg::FontData { data: bytes, index: face.index });
    let resolvers = resvg::usvg::Resolvers { font: &font, ..Default::default() };

    let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="2000" height="2000"><text id="sample" x="0" y="1000" font-size="1000" fill="#201c27">Tt</text></svg>"##;
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default(), &resolvers)
        .map_err(|e| format!("font specimen layout failed: {e}"))?;
    let Some(resvg::usvg::Node::Text(text)) = tree.node_by_id("sample") else {
        return Err("font cannot render the Tt specimen".into());
    };
    let mut glyphs = text.layouted().iter().flat_map(|span| &span.positioned_glyphs).peekable();
    if glyphs.peek().is_none() || glyphs.any(|glyph| glyph.id.0 == 0) {
        return Err("font is missing a glyph for the Tt specimen".into());
    }

    // Measure the shaped outlines before rasterizing, without letting flourishes
    // outside the logical font box shrink the main letterforms.
    let ink = text.flattened().bounding_box().ok_or("font specimen has no visible glyphs")?;
    let bounds = ink.intersect(&text.abs_bounding_box())
        .ok_or("font specimen has no glyphs within its font metrics")?;
    let config = ThumbnailConfig::CANONICAL;
    let width = config.exact_width;
    let height = config.exact_height;
    let scale = (width as f32 * 0.90 / bounds.width())
        .min(height as f32 * 0.84 / bounds.height());
    if !scale.is_finite() || scale <= 0.0 {
        return Err("font has invalid specimen metrics".into());
    }
    let x = (width as f32 - bounds.width() * scale) / 2.0 - bounds.x() * scale;
    let y = (height as f32 - bounds.height() * scale) / 2.0 - bounds.y() * scale;
    let transform = resvg::tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, x, y);
    let mut glyph_image = resvg::tiny_skia::Pixmap::new(width, height)
        .ok_or("could not allocate font specimen")?;
    resvg::render(&tree, transform, &mut glyph_image.as_mut());
    let baseline = y + 1000.0 * scale;
    let top = (0..height).find(|row| {
        glyph_image.pixels()[(*row * width) as usize..((*row + 1) * width) as usize]
            .iter().any(|pixel| pixel.alpha() > 0)
    }).ok_or("font specimen has no visible glyphs on the canvas")? as f32;
    let mut pixmap = render_font_shadow(&glyph_image, baseline, top)?;

    if let Some(rect) = resvg::tiny_skia::Rect::from_xywh(0.0, baseline - 1.0, width as f32, 2.0) {
        let mut paint = resvg::tiny_skia::Paint::default();
        paint.set_color_rgba8(105, 70, 145, 120);
        pixmap.fill_rect(rect, &paint, resvg::tiny_skia::Transform::identity(), None);
    }
    for (row, pixels) in glyph_image.pixels_mut().chunks_mut(width as usize).enumerate() {
        let t = if baseline > top {
            ((row as f32 - top) / (baseline - top)).clamp(0.0, 1.0)
        } else {
            1.0
        };
        let blend = |start: f32, end: f32| (start + (end - start) * t).round() as u8;
        for pixel in pixels {
            *pixel = resvg::tiny_skia::ColorU8::from_rgba(
                blend(86.0, 15.0), blend(59.0, 14.0), blend(105.0, 20.0), pixel.alpha(),
            ).premultiply();
        }
    }
    pixmap.draw_pixmap(0, 0, glyph_image.as_ref(), &Default::default(), Default::default(), None);

    let mut marker_paint = resvg::tiny_skia::Paint::default();
    marker_paint.set_color_rgba8(57, 34, 72, 245);
    for glyph in text.layouted().iter().flat_map(|span| &span.positioned_glyphs) {
        let origin = x + glyph.transform().tx * scale;
        if let Some(rect) = resvg::tiny_skia::Rect::from_xywh(origin - 1.0, baseline - 6.5, 2.0, 13.0) {
            pixmap.fill_rect(rect, &marker_paint, Default::default(), None);
        }
    }

    // tiny-skia stores premultiplied colours; delivery composites straight RGBA.
    let rgba = pixmap.pixels().iter().flat_map(|pixel| {
        let c = pixel.demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    }).collect();
    let image = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or("invalid font specimen buffer")?;
    Ok(RenderOutput {
        image: DynamicImage::ImageRgba8(image),
        renderer: Some("resvg".into()),
        codec: None,
        video_seek_secs: None,
        properties: None,
    })
}

struct SpecimenFont(resvg::usvg::FontData);

impl resvg::usvg::FontResolver for SpecimenFont {
    fn select_font(&self, _: &resvg::usvg::Font) -> Option<resvg::usvg::FontKey> {
        Some(resvg::usvg::FontKey(0))
    }

    fn select_fallback(
        &self, _: char, _: &resvg::usvg::Font, _: &[resvg::usvg::FontKey],
    ) -> Option<resvg::usvg::FontKey> {
        None
    }

    fn load(&self, key: resvg::usvg::FontKey) -> Option<resvg::usvg::FontData> {
        (key == resvg::usvg::FontKey(0)).then(|| self.0.clone())
    }
}

fn render_font_shadow(
    glyphs: &resvg::tiny_skia::Pixmap,
    baseline: f32,
    top: f32,
) -> Result<resvg::tiny_skia::Pixmap, String> {
    use resvg::tiny_skia::{ColorU8, FilterQuality, Pixmap, PixmapPaint, Transform};

    let (width, height) = (glyphs.width(), glyphs.height());
    let mut projection = Pixmap::new(width, height).ok_or("could not allocate font shadow")?;
    if baseline <= top {
        return Ok(projection);
    }
    let mut source = glyphs.clone();
    for (row, pixels) in source.pixels_mut().chunks_mut(width as usize).enumerate() {
        if row as f32 >= baseline.round() {
            pixels.fill(resvg::tiny_skia::PremultipliedColorU8::TRANSPARENT);
        }
    }
    let shadow_height = height as f32 * 0.4;
    let depth = shadow_height / (baseline - top);
    let skew = 0.6;
    let transform = Transform::from_row(1.0, 0.0, -skew, depth, skew * baseline, (1.0 - depth) * baseline);
    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    projection.draw_pixmap(0, 0, source.as_ref(), &paint, transform, None);

    let alpha = image::GrayImage::from_fn(width, height, |x, y| {
        image::Luma([projection.pixels()[(y * width + x) as usize].alpha()])
    });
    let blurred = imageops::blur(&alpha, 0.8);
    for (row, pixels) in projection.pixels_mut().chunks_mut(width as usize).enumerate() {
        let distance = (baseline - row as f32).max(0.0);
        let opacity = (0.30 - 0.16 * distance / shadow_height).max(0.0);
        for (column, pixel) in pixels.iter_mut().enumerate() {
            let alpha = (blurred.get_pixel(column as u32, row as u32).0[0] as f32 * opacity).round() as u8;
            *pixel = ColorU8::from_rgba(63, 42, 78, alpha).premultiply();
        }
    }
    Ok(projection)
}

#[cfg(test)]
mod property_tests {
    use image::GenericImageView;

    use super::*;

    // Original geometric T/t outlines keep these tests independent of system fonts.
    const SPECIMEN_FONT: &[u8] = include_bytes!("../test-data/specimen.ttf");

    fn font_collection(faces: &[&[u8]]) -> Vec<u8> {
        let mut collection = b"ttcf\0\x01\0\0".to_vec();
        collection.extend_from_slice(&(faces.len() as u32).to_be_bytes());
        let mut offset = 12 + faces.len() * 4;
        for face in faces {
            collection.extend_from_slice(&(offset as u32).to_be_bytes());
            offset += face.len();
        }
        for face in faces {
            let mut font = face.to_vec();
            let tables = u16::from_be_bytes([font[4], font[5]]) as usize;
            for i in 0..tables {
                let offset = 12 + i * 16 + 8;
                let original = u32::from_be_bytes(font[offset..offset + 4].try_into().unwrap());
                font[offset..offset + 4].copy_from_slice(
                    &(original + collection.len() as u32).to_be_bytes(),
                );
            }
            collection.extend_from_slice(&font);
        }
        collection
    }

    fn without_table(font: &[u8], tag: &[u8; 4]) -> Vec<u8> {
        let mut font = font.to_vec();
        let tables = u16::from_be_bytes([font[4], font[5]]) as usize;
        let entry = (0..tables).map(|i| 12 + i * 16)
            .find(|&offset| &font[offset..offset + 4] == tag).unwrap();
        font[entry..entry + 4].copy_from_slice(b"none");
        font
    }

    #[test]
    fn font_specimen_uses_canonical_transparent_canvas_and_source_font() {
        let output = render_font(&mut Cursor::new(SPECIMEN_FONT)).unwrap();
        let image = output.image.to_rgba8();
        let config = ThumbnailConfig::CANONICAL;
        assert_eq!(image.dimensions(), (config.exact_width, config.exact_height));
        assert_eq!(output.renderer.as_deref(), Some("resvg"));
        assert!(output.properties.is_none());
        assert_eq!(image.get_pixel(0, 0).0[3], 0);
        assert!(image.pixels().filter(|pixel| pixel.0[3] > 128).count() > 1000);
        assert!(image.pixels().any(|pixel| {
            let [r, g, b, a] = pixel.0;
            a > 0 && a < 255 && r > 20 && g > 15 && b > r
        }), "antialiased pixels must use straight-alpha text colour");
    }

    #[test]
    fn font_specimen_draws_only_the_baseline_and_vertical_markers() {
        let output = render_font(&mut Cursor::new(SPECIMEN_FONT)).unwrap();
        let image = output.image.to_rgba8();
        let mut runs = Vec::new();
        let mut total = 0u32;
        for y in 0..image.height() {
            let alpha = image.get_pixel(0, y).0[3] as u32;
            if alpha > 0 {
                total += alpha;
            } else if total > 0 {
                runs.push(total);
                total = 0;
            }
        }
        if total > 0 {
            runs.push(total);
        }
        runs.sort_unstable();
        assert_eq!(runs.len(), 1);
        assert!(runs[0] >= 220, "baseline should cover approximately two pixels");

        let baseline = (0..image.height()).max_by_key(|&y| image.get_pixel(0, y).0[3]).unwrap();
        let is_marker = |pixel: image::Rgba<u8>| {
            let [r, g, b, a] = pixel.0;
            (50..=65).contains(&r) && (30..=45).contains(&g) && (65..=85).contains(&b) && a >= 200
        };
        let marker_x = (0..50).find(|&x| is_marker(*image.get_pixel(x, baseline - 4)))
            .expect("first glyph should have a vertical baseline marker");
        assert!(is_marker(*image.get_pixel(marker_x, baseline + 4)));
        assert!(!is_marker(*image.get_pixel(marker_x + 5, baseline)), "marker must not have a horizontal stroke");
    }

    #[test]
    fn font_shadow_is_projected_and_fades_away_from_baseline() {
        use resvg::tiny_skia::{Pixmap, Rect};

        let mut glyphs = Pixmap::new(250, 200).unwrap();
        let mut paint = resvg::tiny_skia::Paint::default();
        paint.set_color_rgba8(0, 0, 0, 255);
        glyphs.fill_rect(
            Rect::from_xywh(20.0, 20.0, 50.0, 160.0).unwrap(),
            &paint,
            Default::default(), None,
        );
        let shadow = render_font_shadow(&glyphs, 180.0, 20.0).unwrap();
        let alpha = |x: usize, y: usize| shadow.pixels()[y * 250 + x].alpha();
        assert_eq!(alpha(130, 90), 0);
        let far = alpha(130, 110);
        let near = alpha(50, 170);
        assert!((25..=50).contains(&far), "faint shadow near its 40% height: {far}");
        assert!(near > far && near < 90, "shadow should be softer at its base: {near}");
    }

    #[test]
    fn font_shadow_does_not_project_descenders() {
        use resvg::tiny_skia::{Pixmap, Rect};

        let mut glyphs = Pixmap::new(250, 200).unwrap();
        let mut paint = resvg::tiny_skia::Paint::default();
        paint.set_color_rgba8(0, 0, 0, 255);
        glyphs.fill_rect(
            Rect::from_xywh(20.0, 181.0, 50.0, 10.0).unwrap(),
            &paint,
            Default::default(), None,
        );
        let shadow = render_font_shadow(&glyphs, 180.0, 20.0).unwrap();
        assert!(shadow.pixels().iter().all(|pixel| pixel.alpha() == 0));
    }

    #[test]
    fn font_specimen_rejects_invalid_input() {
        assert!(render_font(&mut Cursor::new(b"not a font")).is_err());
    }

    #[test]
    fn font_collection_renders_its_first_face() {
        let second = without_table(SPECIMEN_FONT, b"cmap");
        let collection = font_collection(&[SPECIMEN_FONT, &second]);
        let actual = render_font(&mut Cursor::new(collection)).unwrap().image.to_rgba8();
        let expected = render_font(&mut Cursor::new(SPECIMEN_FONT)).unwrap().image.to_rgba8();
        assert_eq!(actual, expected);
    }

    #[test]
    fn font_collection_uses_the_first_readable_face_index() {
        let unnamed = without_table(SPECIMEN_FONT, b"name");
        let collection = font_collection(&[&unnamed, SPECIMEN_FONT]);
        let actual = render_font(&mut Cursor::new(collection)).unwrap().image.to_rgba8();
        let expected = render_font(&mut Cursor::new(SPECIMEN_FONT)).unwrap().image.to_rgba8();
        assert_eq!(actual, expected);
    }

    #[test]
    fn font_specimen_rejects_missing_character_map_without_fallback() {
        let missing = without_table(SPECIMEN_FONT, b"cmap");
        let collection = font_collection(&[&missing, SPECIMEN_FONT]);
        assert!(render_font(&mut Cursor::new(missing)).is_err());
        assert!(render_font(&mut Cursor::new(collection)).is_err());
    }

    #[test]
    fn svg_reports_dimensions_without_raster_depth() {
        let mut svg = Cursor::new(br#"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="480"><rect width="640" height="480" fill="red"/></svg>"#.to_vec());
        let output = render_svg(&mut svg).unwrap();
        let properties = output.properties.unwrap();
        assert_eq!(properties["width"], 640);
        assert_eq!(properties["height"], 480);
        assert!(properties.get("bpp").is_none());
        assert_eq!(output.image.dimensions(), (500, 375));
        assert_eq!(output.image.to_rgba8().get_pixel(0, 0).0, [255, 0, 0, 255]);
    }

    #[test]
    fn svg_does_not_load_system_fonts() {
        let mut svg = Cursor::new(br#"<svg xmlns="http://www.w3.org/2000/svg" width="100" height="100"><text x="0" y="50" font-size="40">Tt</text></svg>"#.to_vec());
        let output = render_svg(&mut svg).unwrap();
        assert!(output.image.to_rgba8().pixels().all(|pixel| pixel.0[3] == 0));
    }

    #[test]
    fn image_crate_depth_excludes_alpha() {
        tier1::ux::init();
        let image = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 128])));
        let mut data = Cursor::new(Vec::new());
        image.write_to(&mut data, image::ImageFormat::Png).unwrap();
        data.set_position(0);
        let properties = collect_and_decode_image_crate(Box::new(data), None, "png")
            .unwrap().properties.unwrap();
        assert_eq!(properties["bpp"], 24);
    }
}

//  Raw TIFF preview extraction
//
// TIFF-based raw formats (DNG, CR2, NEF, …) embed a JPEG preview inside a
// SubIFD (tag 0x014A).  The SubIFD offset array lives in IFD0 (in the first
// 32 KB, already cached from inspect), but each SubIFD entry table is at a
// file offset of 100 KB–400 KB.
//
// Strategy: after taking the reader, do everything synchronously in
// spawn_blocking - seek + read to each SubIFD table, find the best JPEG
// preview strip, seek + read the JPEG bytes, then decode.  No async or trait
// plumbing needed; the ReadSeek reader issues Range requests on demand via
// block_on internally.

/// Try to extract an embedded JPEG preview from a TIFF-based raw file.
///
/// Takes the already-taken streaming reader from `render_image`.  Returns
/// `Some(RenderOutput)` on success or `None` (with the reader passed back)
/// so callers can fall through to libav.
fn extract_raw_preview(
    reader: Box<dyn ReadSeek + Send>,
) -> Result<RenderOutput, Box<dyn ReadSeek + Send>> {
    #[allow(unused_mut)]
    let mut reader = reader;
    use image::GenericImageView;
    use std::io::{Read, SeekFrom};

    // Read the TIFF header (first 32 KB - likely already cached).
    const HDR: usize = 32 * 1024;
    let mut header = vec![0u8; HDR];
    if reader.seek(SeekFrom::Start(0)).is_err() {
        return Err(reader);
    }
    let n = reader.read(&mut header).unwrap_or(0);
    header.truncate(n);
    if header.len() < 8 {
        return Err(reader);
    }

    let little = match &header[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return Err(reader),
    };
    if raw_u16(&header, 2, little) != Some(42) {
        return Err(reader);
    }

    let sub_offs = raw_subifd_offsets(&header, little);
    if sub_offs.is_empty() {
        return Err(reader);
    }

    // Fetch each SubIFD entry table (~512 B each) and pick the largest
    // JPEG-compressed strip up to 10 MB.
    let mut best: Option<(u64, usize)> = None;
    let mut sub_buf = vec![0u8; 512];
    for off in sub_offs {
        if reader.seek(SeekFrom::Start(off)).is_err() {
            continue;
        }
        let n = reader.read(&mut sub_buf).unwrap_or(0);
        let Some((jpeg_off, jpeg_len)) = raw_ifd_jpeg_span(&sub_buf[..n], little) else {
            continue;
        };
        if !(4..=10_000_000).contains(&jpeg_len) {
            continue;
        }
        if best.is_none_or(|(_, bl)| jpeg_len > bl) {
            best = Some((jpeg_off, jpeg_len));
        }
    }

    let (jpeg_off, jpeg_len) = match best {
        Some(b) => b,
        None => return Err(reader),
    };

    let mut jpeg_bytes = vec![0u8; jpeg_len];
    if reader.seek(SeekFrom::Start(jpeg_off)).is_err() {
        return Err(reader);
    }
    reader.read_exact(&mut jpeg_bytes).ok(); // may be partial on EOF
    jpeg_bytes.retain(|_| true); // keep whatever was read

    if jpeg_bytes.len() < 4 || jpeg_bytes[0] != 0xFF || jpeg_bytes[1] != 0xD8 {
        return Err(reader);
    }
    tbr_debug!("[tier2] raw_preview: {} bytes JPEG @ offset {}", jpeg_bytes.len(), jpeg_off);

    let mut img = match image::load_from_memory(&jpeg_bytes) {
        Ok(i) => i,
        Err(_) => return Err(reader),
    };
    let (src_w, src_h) = img.dimensions();
    let depth = img.color().bits_per_pixel();

    // The embedded JPEG in DNG files is often physically rotated 90° CW in its
    // bytes, and may also carry an EXIF orientation tag. To avoid double-rotation
    // when an EXIF tag is present, we must undo the physical rotation first.
    // A 270° CW rotation corrects a 90° CW physical rotation.
    img = DynamicImage::ImageRgba8(img.to_rgba8()).rotate270();

    // Do not apply EXIF orientation for raw-container previews.
    //
    // Many DNG/RAW files embed a JPEG preview that is already physically
    // oriented for display while still carrying a copied orientation tag
    // from the parent container. Applying EXIF here can double-rotate the
    // preview (commonly +90°). For raw previews we treat decoded pixels as
    // display-ready and skip orientation transforms.
    let cfg = ThumbnailConfig::CANONICAL;
    let img = pre_scale(img, cfg.exact_width, cfg.exact_height);

    Ok(RenderOutput {
        image: img,
        renderer: Some("raw_preview".into()),
        codec: None,
        video_seek_secs: None,
        properties: Some(serde_json::json!({ "width": src_w, "height": src_h, "bpp": depth })),
    })
}

/// Collect SubIFD (tag 0x014A) file offsets from IFD0 that lie beyond `bytes.len()`.
fn raw_subifd_offsets(bytes: &[u8], little: bool) -> Vec<u64> {
    let ifd0_off = match raw_u32(bytes, 4, little) {
        Some(v) => v as usize,
        None => return vec![],
    };
    if ifd0_off + 2 > bytes.len() {
        return vec![];
    }
    let count = match raw_u16(bytes, ifd0_off, little) {
        Some(v) => v as usize,
        None => return vec![],
    };
    let mut result = vec![];
    for i in 0..count {
        let e = ifd0_off + 2 + i * 12;
        if e + 12 > bytes.len() {
            break;
        }
        let tag = match raw_u16(bytes, e, little) {
            Some(v) => v,
            None => break,
        };
        let ft = match raw_u16(bytes, e + 2, little) {
            Some(v) => v,
            None => break,
        };
        let fc = match raw_u32(bytes, e + 4, little) {
            Some(v) => v as usize,
            None => break,
        };
        let v = match raw_u32(bytes, e + 8, little) {
            Some(v) => v as usize,
            None => break,
        };
        if tag != 0x014A || ft != 4 {
            continue;
        }
        if fc == 1 {
            if v > bytes.len() {
                result.push(v as u64);
            }
        } else {
            for j in 0..fc.min(32) {
                if let Some(off) = raw_u32(bytes, v + j * 4, little)
                    && off as usize > bytes.len()
                {
                    result.push(off as u64);
                }
            }
        }
    }
    result
}

/// Parse a small IFD buffer for a JPEG-compressed strip.
///
/// Returns `(jpeg_file_offset, jpeg_byte_count)` when Compression ∈ {6, 7}
/// and both StripOffsets + StripByteCounts are present.
fn raw_ifd_jpeg_span(data: &[u8], little: bool) -> Option<(u64, usize)> {
    if data.len() < 2 {
        return None;
    }
    let count = raw_u16(data, 0, little)? as usize;
    let mut compression: Option<u16> = None;
    let mut strip_off: Option<u64> = None;
    let mut strip_cnt: Option<usize> = None;
    for i in 0..count {
        let e = 2 + i * 12;
        if e + 12 > data.len() {
            break;
        }
        let tag = match raw_u16(data, e, little) {
            Some(v) => v,
            None => break,
        };
        let v = match raw_u32(data, e + 8, little) {
            Some(v) => v as u64,
            None => break,
        };
        match tag {
            0x0103 => compression = Some(v as u16),
            0x0111 => strip_off = Some(v),
            0x0117 => strip_cnt = Some(v as usize),
            _ => {}
        }
    }
    if !matches!(compression, Some(6 | 7)) {
        return None;
    }
    Some((strip_off?, strip_cnt?))
}

#[inline]
fn raw_u16(b: &[u8], off: usize, little: bool) -> Option<u16> {
    let s: [u8; 2] = b.get(off..off + 2)?.try_into().ok()?;
    Some(if little { u16::from_le_bytes(s) } else { u16::from_be_bytes(s) })
}
#[inline]
fn raw_u32(b: &[u8], off: usize, little: bool) -> Option<u32> {
    let s: [u8; 4] = b.get(off..off + 4)?.try_into().ok()?;
    Some(if little { u32::from_le_bytes(s) } else { u32::from_be_bytes(s) })
}

/// Render a still image.
async fn render_image(cook: &mut dyn RenderCook, ext: &str, content_length: Option<u64>) -> bool {
    let reader = match cook.take_reader() {
        Some(r) => r,
        None => return render_image_fallback(cook, ext, content_length).await,
    };

    let ext_owned = ext.to_string();
    tbr_debug!("[tier2] render_image: streaming reader  ext={ext}");

    let (result, avio_bytes): (Option<RenderOutput>, u64) = if is_image_crate_format(ext) {
        tokio::task::spawn_blocking(move || {
            (collect_and_decode_image_crate(reader, content_length, &ext_owned), 0u64)
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    } else if is_raw_format(&ext_owned) {
        // Raw format: try SubIFD JPEG preview first; fall back to libav.
        tokio::task::spawn_blocking(move || {
            match extract_raw_preview(reader) {
                Ok(out) => (Some(out), 0u64),
                Err(reader) => {
                    // No extractable preview - some raw formats (e.g. CR3) use
                    // a MOV/ISOBMFF container that libav can handle.
                    let mut reader = reader;
                    let rotation_hint = container_rotation_hint(&mut *reader);
                    crate::avdecode::decode_with_libav(
                        reader,
                        content_length,
                        Some(ext_owned),
                        rotation_hint,
                        None,
                    )
                }
            }
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    } else if is_jxl_format(&ext_owned) {
        tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            let result = decode_jxl(&mut *reader);
            (result, 0u64)
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    } else if is_svg_format(&ext_owned) {
        tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            let result = render_svg(&mut *reader);
            (result, 0u64)
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    } else if is_jpeg_format(&ext_owned) {
        // Check for arithmetic coding before committing to libav.
        // Arithmetic JPEGs (SOF9) are not supported by libav's mjpeg
        // decoder.  Return false so the cook can fall back to tier 3.
        tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            if detect_arithmetic_jpeg(&mut *reader) {
                tbr_debug!("[tier2] arithmetic JPEG detected - deferring to tier 3");
                // Reader is dropped here.  The renderer returns false,
                // which tells the cook the format was not handled.
                // The cook marks the result as Unavailable and finishes.
                // If a tier 3 handoff is configured, the cook escalates.
                return (None, 0u64);
            }
            let rotation_hint = container_rotation_hint(&mut *reader);
            crate::avdecode::decode_with_libav(
                reader,
                content_length,
                Some(ext_owned),
                rotation_hint,
                None,
            )
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    } else {
        // Sniff container rotation inside spawn_blocking (reader may block).
        tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            let rotation_hint = container_rotation_hint(&mut *reader);
            crate::avdecode::decode_with_libav(
                reader,
                content_length,
                Some(ext_owned),
                rotation_hint,
                None,
            )
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    };

    if avio_bytes > 0 {
        cook.set_bytes_consumed(avio_bytes);
    }

    // Scene-linear formats (EXR, HDR) need a gamma curve applied before
    // they hit the deliver step, otherwise they look dark and crushed.
    let result = result.map(|mut out| {
        if tier1::dispatch::is_linear(ext) {
            out.image = linear_to_srgb(out.image);
        }
        out
    });

    apply_result(cook, result)
}

/// Fallback: re-fetch the URL when no live connection is available.
async fn render_image_fallback(
    cook: &mut dyn RenderCook,
    ext: &str,
    _content_length: Option<u64>,
) -> bool {
    let url = cook.input_url().to_string();
    let ext_owned = ext.to_string();
    let Some(bytes) = fetch_url(&url).await else {
        cook.fail_cook("fallback fetch failed (connection was not available)");
        return true;
    };
    let cl = Some(bytes.len() as u64);
    let (result, avio_bytes): (Option<RenderOutput>, u64) = if is_image_crate_format(ext) {
        tokio::task::spawn_blocking(move || {
            (
                collect_and_decode_image_crate(
                    Box::new(Cursor::new(bytes)) as Box<dyn ReadSeek + Send>,
                    cl,
                    &ext_owned,
                ),
                0u64,
            )
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    } else {
        let rotation_hint = isobmff_irot_rotation(&bytes);
        tokio::task::spawn_blocking(move || {
            let reader: Box<dyn ReadSeek + Send> = Box::new(Cursor::new(bytes));
            crate::avdecode::decode_with_libav(reader, cl, Some(ext_owned), rotation_hint, None)
        })
        .await
        .ok()
        .unwrap_or((None, 0))
    };
    if avio_bytes > 0 {
        cook.set_bytes_consumed(avio_bytes);
    }
    apply_result(cook, result)
}

/// Render a vector image (SVG) or font specimen via resvg.
async fn render_vector(cook: &mut dyn RenderCook, ext: &str, _content_length: Option<u64>) -> bool {
    // Vector containers this tier has no renderer for - notably woff/woff2,
    // which are vectors but have no specimen path - are declined before the
    // reader is consumed, so the cook serves the vector placeholder and a
    // higher tier still sees an intact connection.
    if !is_svg_format(ext) && !tier1::dispatch::handles(ext, 2, Handler::Font) {
        tbr_debug!("[tier2] no vector renderer for {ext} - deferring to higher tier");
        return false;
    }

    let reader = match cook.take_reader() {
        Some(r) => r,
        None => {
            cook.fail_cook("tier2: vector render requires a live connection");
            return true;
        }
    };

    let ext_owned = ext.to_string();
    tbr_debug!("[tier2] render_vector: streaming reader  ext={ext}");

    if tier1::dispatch::handles(&ext_owned, 2, Handler::Font) {
        let result = tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            render_font(&mut *reader)
        }).await;
        match result {
            Ok(Ok(output)) => apply_render_output(cook, output),
            Ok(Err(error)) => cook.fail_cook(&format!("font render failed: {error}")),
            Err(error) => cook.fail_cook(&format!("font render task failed: {error}")),
        }
        return true;
    }

    let result = if is_svg_format(&ext_owned) {
        tokio::task::spawn_blocking(move || {
            let mut reader = reader;
            render_svg(&mut *reader)
        })
        .await
        .ok()
        .flatten()
    } else {
        None
    };

    apply_result(cook, result)
}

/// Render a video thumbnail.
///
/// First pass behavior:
/// - seek to ~1s into the stream (`-ss 1` equivalent)
/// - decode first frame after seek
/// - scale to cover the canonical thumbnail dimensions
async fn render_video(cook: &mut dyn RenderCook, ext: &str, content_length: Option<u64>) -> bool {
    const VIDEO_SEEK_SECS: f64 = 1.0;

    let reader = match cook.take_reader() {
        Some(r) => r,
        None => {
            let url = cook.input_url().to_string();
            let ext_owned = ext.to_string();
            let Some(bytes) = fetch_url(&url).await else {
                cook.fail_cook("tier2: video fallback fetch failed");
                return true;
            };
            let cl = Some(bytes.len() as u64);
            let (result, avio_bytes) = tokio::task::spawn_blocking(move || {
                let reader: Box<dyn ReadSeek + Send> = Box::new(Cursor::new(bytes));
                crate::avdecode::decode_with_libav(
                    reader,
                    cl,
                    Some(ext_owned),
                    0,
                    Some(VIDEO_SEEK_SECS),
                )
            })
            .await
            .ok()
            .unwrap_or((None, 0));
            if avio_bytes > 0 {
                cook.set_bytes_consumed(avio_bytes);
            }
            return apply_result(cook, result);
        }
    };

    let ext_owned = ext.to_string();
    tbr_debug!("[tier2] render_video: streaming reader  ext={ext}  seek={VIDEO_SEEK_SECS}s");

    let (result, avio_bytes) = tokio::task::spawn_blocking(move || {
        crate::avdecode::decode_with_libav(
            reader,
            content_length,
            Some(ext_owned),
            0,
            Some(VIDEO_SEEK_SECS),
        )
    })
    .await
    .ok()
    .unwrap_or((None, 0));

    if avio_bytes > 0 {
        cook.set_bytes_consumed(avio_bytes);
    }
    apply_result(cook, result)
}

/// Decode an in-memory image buffer with the `image` crate.
///
/// `load_from_memory` sniffs the format from magic bytes.  TGA has none, so it
/// must be named explicitly or the sniff fails with "unknown format".
fn decode_image_bytes(bytes: &[u8], ext: &str) -> Option<DynamicImage> {
    match ext {
        "tga" => image::load_from_memory_with_format(bytes, image::ImageFormat::Tga).ok(),
        _ => image::load_from_memory(bytes).ok(),
    }
}

/// Drain `reader` via `read_to_end`, then decode with the `image` crate.
/// Runs inside `spawn_blocking` - blocking I/O is expected.
///
/// For JPEG sources, [`decode_jpeg_dct`] is tried first: it uses the
/// `jpeg-decoder` crate's DCT-level power-of-two downscaling to avoid
/// decoding the full-resolution pixel buffer when only a small thumbnail
/// is needed.  For a 12 MP source image this typically reduces the number
/// of pixels decoded by 64× (1/8 scale) before any software resize.
fn collect_and_decode_image_crate(
    mut reader: Box<dyn ReadSeek + Send>,
    content_length: Option<u64>,
    ext: &str,
) -> Option<RenderOutput> {
    use image::GenericImageView;

    let t_read = std::time::Instant::now();
    let mut bytes = Vec::with_capacity(content_length.unwrap_or(65536) as usize);
    std::io::Read::read_to_end(&mut reader, &mut bytes).ok()?;
    tbr_debug!(
        "[tier2] collect_and_decode_image_crate: {} bytes  ext={}  read={:?}",
        bytes.len(),
        ext,
        t_read.elapsed()
    );

    // Read EXIF orientation before decoding - the `image` crate does not
    // apply it automatically.
    let orientation = exif_orientation(&bytes);

    let cfg = ThumbnailConfig::CANONICAL;

    // For JPEG, attempt a fast DCT-downscaled decode first.
    let t_decode = std::time::Instant::now();
    let (img, src_w, src_h, depth) = if matches!(ext, "jpeg" | "jpg") {
        match decode_jpeg_dct(&bytes, cfg.exact_width as u16, cfg.exact_height as u16) {
            Some(t) => t,
            None => {
                let img = decode_image_bytes(&bytes, ext)?;
                let (w, h) = img.dimensions();
                let color = img.color();
                let d = u32::from(color.bits_per_pixel())
                    - if color.has_alpha() {
                        u32::from(color.bits_per_pixel()) / u32::from(color.channel_count())
                    } else {
                        0
                    };
                (img, w, h, d)
            }
        }
    } else {
        let img = decode_image_bytes(&bytes, ext)?;
        let (w, h) = img.dimensions();
        let color = img.color();
        let d = u32::from(color.bits_per_pixel())
            - if color.has_alpha() {
                u32::from(color.bits_per_pixel()) / u32::from(color.channel_count())
            } else {
                0
            };
        (img, w, h, d)
    };

    tbr_debug!("[tier2] decode {:?} -> {}x{} depth={}", t_decode.elapsed(), src_w, src_h, depth);

    // Apply EXIF orientation correction.
    let img = apply_exif_orientation(img, orientation);
    let t_prescale = std::time::Instant::now();
    let img = pre_scale(img, cfg.exact_width, cfg.exact_height);
    tbr_debug!(
        "[tier2] pre_scale {:?} -> {}x{}",
        t_prescale.elapsed(),
        img.width(),
        img.height()
    );

    Some(RenderOutput {
        image: img,
        renderer: Some("image_crate".into()),
        codec: None,
        video_seek_secs: None,
        properties: Some(serde_json::json!({ "width": src_w, "height": src_h, "bpp": depth })),
    })
}

/// Decode a JPEG using DCT power-of-two downscaling.
///
/// Requests the smallest DCT scale factor that still produces an output
/// at least `req_w × req_h` pixels in both dimensions, then returns a
/// `DynamicImage` along with the *original* source dimensions and bit depth.
///
/// Returns `None` when the image is already close to the target size (no
/// scaling benefit) or when `jpeg-decoder` cannot parse the data, so the
/// caller can fall back to `image::load_from_memory`.
fn decode_jpeg_dct(bytes: &[u8], req_w: u16, req_h: u16) -> Option<(DynamicImage, u32, u32, u32)> {
    use jpeg_decoder::PixelFormat;
    use std::io::Cursor;

    let mut dec = jpeg_decoder::Decoder::new(Cursor::new(bytes));
    dec.read_info().ok()?;
    let orig_info = dec.info()?;
    let src_w = orig_info.width as u32;
    let src_h = orig_info.height as u32;
    let depth = orig_info.pixel_format.pixel_bytes() as u32 * 8;

    // Only apply DCT scaling when the source is meaningfully larger than the
    // target - if we're already within 2× in both axes the decoder overhead
    // of scale() isn't worth it; fall back to the image crate path.
    if src_w <= req_w as u32 * 2 && src_h <= req_h as u32 * 2 {
        return None;
    }

    // scale() picks the largest power-of-two divisor such that the output is
    // still ≥ (req_w, req_h).  E.g. 4032×3024 → req 250×200 → picks 1/8
    // → output 504×378, skipping 64× the pixel work.
    let (out_w, out_h) = dec.scale(req_w, req_h).ok()?;
    let pixels = dec.decode().ok()?;

    let img = match orig_info.pixel_format {
        PixelFormat::L8 => {
            let buf = image::GrayImage::from_raw(out_w as u32, out_h as u32, pixels)?;
            DynamicImage::ImageLuma8(buf)
        }
        PixelFormat::RGB24 => {
            let buf = image::RgbImage::from_raw(out_w as u32, out_h as u32, pixels)?;
            DynamicImage::ImageRgb8(buf)
        }
        PixelFormat::CMYK32 => {
            // jpeg-decoder yields raw CMYK bytes; convert to RGB.
            let rgb: Vec<u8> = pixels
                .chunks_exact(4)
                .flat_map(|c| {
                    let (cc, mm, yy, kk) = (
                        c[0] as f32 / 255.0,
                        c[1] as f32 / 255.0,
                        c[2] as f32 / 255.0,
                        c[3] as f32 / 255.0,
                    );
                    [
                        ((1.0 - cc) * (1.0 - kk) * 255.0) as u8,
                        ((1.0 - mm) * (1.0 - kk) * 255.0) as u8,
                        ((1.0 - yy) * (1.0 - kk) * 255.0) as u8,
                    ]
                })
                .collect();
            let buf = image::RgbImage::from_raw(out_w as u32, out_h as u32, rgb)?;
            DynamicImage::ImageRgb8(buf)
        }
        // L16 or any future format: fall back to image crate.
        _ => return None,
    };

    Some((img, src_w, src_h, depth))
}

/// Write a `RenderOutput` (or failure) into the cook.  Always returns `true`.
fn apply_result(cook: &mut dyn RenderCook, result: Option<RenderOutput>) -> bool {
    tbr_debug!("[tier2] result: {}", if result.is_some() { "ok" } else { "decode failed" });
    match result {
        Some(out) => apply_render_output(cook, out),
        None => cook.fail_cook("render failed: could not decode image"),
    }
    true
}

/// Fast thumbnail pre-scale that covers `target_w x target_h`.
///
/// Delegates to tier1's [`pre_scale_to_target`](tier1::pipeline::pre_scale_to_target):
/// 2x2 box-average halvings down to ~2x the target, then a Triangle step for
/// the remainder.  Running Lanczos3 straight from full resolution cost ~78 ms
/// on a 1920x1920 source for pixels that are immediately cropped down to a
/// 250x200 JPEG; the box path is ~4x faster and keeps the same output whichever
/// tier rendered the source.
fn pre_scale(img: DynamicImage, target_w: u32, target_h: u32) -> DynamicImage {
    tier1::pipeline::pre_scale_to_target(img, target_w, target_h)
}

/// Fallback: fetch `url` - supports both `http(s)://` and `file://`.
///
/// A handoff cook arrives with no live connection, so this is the only fetch
/// the receiving renderer makes.  Keep one client (and therefore one
/// connection pool with warm TLS sessions) for the life of the process:
/// `reqwest::get` builds a throwaway client per call, which pays a fresh DNS
/// lookup, TCP connect and TLS handshake on every handoff.
fn fetch_client() -> &'static reqwest::Client {
    static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(120))
            .tcp_nodelay(true)
            .build()
            .unwrap_or_default()
    })
}

pub async fn fetch_url(url: &str) -> Option<Vec<u8>> {
    if let Some(path) = tier1::local_path::path_from_file_url(url) {
        return tokio::fs::read(path).await.ok();
    }
    let resp = fetch_client().get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    resp.bytes().await.ok().map(|b| b.to_vec())
}

//  EXIF orientation

/// Extract the EXIF Orientation tag (0x0112) from a JPEG or TIFF byte slice.
/// Returns the raw tag value (1–8), or 1 (normal) if absent or unreadable.
fn exif_orientation(bytes: &[u8]) -> u8 {
    // JPEG: scan APP segments for the Exif APP1, then read IFD0 tag 0x0112.
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut pos = 2usize;
        while pos + 4 <= bytes.len() {
            if bytes[pos] != 0xFF {
                break;
            }
            let marker = bytes[pos + 1];
            if marker == 0xD9 {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]) as usize;
            if seg_len < 2 {
                break;
            }
            let seg_end = (pos + 2 + seg_len).min(bytes.len());
            if marker == 0xE1 {
                let payload = &bytes[(pos + 4).min(seg_end)..seg_end];
                if payload.len() >= 6
                    && &payload[..6] == b"Exif\x00\x00"
                    && let Some(v) = read_tiff_orientation(&payload[6..])
                {
                    return v;
                }
            }
            pos = pos + 2 + seg_len;
        }
    }
    // TIFF: orientation is directly in IFD0.
    if bytes.len() >= 8
        && (bytes.starts_with(b"II") || bytes.starts_with(b"MM"))
        && let Some(v) = read_tiff_orientation(bytes)
    {
        return v;
    }
    1
}

/// Read TIFF IFD0 tag 0x0112 (Orientation) from a raw TIFF byte slice.
fn read_tiff_orientation(tiff: &[u8]) -> Option<u8> {
    if tiff.len() < 8 {
        return None;
    }
    let little = match &tiff[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let magic = if little {
        u16::from_le_bytes([tiff[2], tiff[3]])
    } else {
        u16::from_be_bytes([tiff[2], tiff[3]])
    };
    if magic != 42 {
        return None;
    }
    let ifd0_off = read_u32_le_be(tiff, 4, little)? as usize;
    if ifd0_off + 2 > tiff.len() {
        return None;
    }
    let count = read_u16_le_be(tiff, ifd0_off, little)? as usize;
    for i in 0..count {
        let e = ifd0_off + 2 + i * 12;
        if e + 12 > tiff.len() {
            break;
        }
        let tag = match read_u16_le_be(tiff, e, little) {
            Some(v) => v,
            None => break,
        };
        if tag == 0x0112 {
            // SHORT value is stored in the 4-byte value/offset field.
            let v = read_u16_le_be(tiff, e + 8, little).unwrap_or(1) as u8;
            return Some(v.clamp(1, 8));
        }
    }
    None
}

fn read_u16_le_be(data: &[u8], off: usize, little: bool) -> Option<u16> {
    if off + 2 > data.len() {
        return None;
    }
    Some(if little {
        u16::from_le_bytes([data[off], data[off + 1]])
    } else {
        u16::from_be_bytes([data[off], data[off + 1]])
    })
}

//  Linear → sRGB gamma correction

/// Scene-linear formats (EXR, HDR, Radiance RGBe, …) store light values
/// proportionally.  Without tone-mapping they render dark and crushed on an
/// sRGB display.  Apply a simple gamma-2.2 curve so the deliver step works
/// with perceptually-correct pixel data.
///
/// This is intentionally a fast approximation - not a full colour pipeline.
/// Targeted at thumbnail-quality output where the primary goal is legibility.
fn linear_to_srgb(img: image::DynamicImage) -> image::DynamicImage {
    /// sRGB transfer function (approximated as pure gamma 2.2).
    const GAMMA: f64 = 1.0 / 2.2;

    fn gamma_correct(p: &mut image::Rgb<u8>) {
        for c in &mut p.0 {
            let linear = *c as f64 / 255.0;
            let srgb = linear.powf(GAMMA);
            *c = (srgb * 255.0).round() as u8;
        }
    }

    fn gamma_correct_rgba(p: &mut image::Rgba<u8>) {
        for c in 0..3 {
            let linear = p.0[c] as f64 / 255.0;
            let srgb = linear.powf(GAMMA);
            p.0[c] = (srgb * 255.0).round() as u8;
        }
        // Alpha is not colour - leave it alone.
    }

    match img {
        image::DynamicImage::ImageRgb8(mut buf) => {
            buf.pixels_mut().for_each(gamma_correct);
            image::DynamicImage::ImageRgb8(buf)
        }
        image::DynamicImage::ImageRgba8(mut buf) => {
            buf.pixels_mut().for_each(gamma_correct_rgba);
            image::DynamicImage::ImageRgba8(buf)
        }
        other => other,
    }
}

fn read_u32_le_be(data: &[u8], off: usize, little: bool) -> Option<u32> {
    if off + 4 > data.len() {
        return None;
    }
    Some(if little {
        u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
    } else {
        u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
    })
}

/// Apply an EXIF orientation value (1–8) to a decoded image.
///
/// EXIF orientations:
///  1 = normal (no-op); 2 = flip H; 3 = rotate 180; 4 = flip V;
///  5 = transpose (rotate 90 CW + flip H); 6 = rotate 90 CW;
///  7 = transverse (rotate 270 CW + flip H); 8 = rotate 270 CW
fn apply_exif_orientation(img: DynamicImage, orientation: u8) -> DynamicImage {
    match orientation {
        2 => DynamicImage::ImageRgb8(imageops::flip_horizontal(&img.into_rgb8())),
        3 => img.rotate180(),
        4 => DynamicImage::ImageRgb8(imageops::flip_vertical(&img.into_rgb8())),
        5 => {
            let r = img.rotate90();
            DynamicImage::ImageRgb8(imageops::flip_horizontal(&r.into_rgb8()))
        }
        6 => img.rotate90(),
        7 => {
            let r = img.rotate270();
            DynamicImage::ImageRgb8(imageops::flip_horizontal(&r.into_rgb8()))
        }
        8 => img.rotate270(),
        _ => img,
    }
}

//  ISOBMFF / HEIC container rotation

/// Read the ISOBMFF `irot` box from a seekable reader and return the
/// equivalent clockwise rotation in degrees (0 / 90 / 180 / 270).
/// Seeks back to position 0 afterwards so the caller can reuse the reader.
fn container_rotation_hint(reader: &mut dyn tier1::ReadSeek) -> i32 {
    use std::io::SeekFrom;
    let mut header = [0u8; 65536];
    let n = reader.read(&mut header).unwrap_or(0);
    let _ = reader.seek(SeekFrom::Start(0));
    isobmff_irot_rotation(&header[..n])
}

/// Scan a byte slice for the ISOBMFF `irot` box and return the clockwise
/// rotation in degrees that it encodes.
///
/// The `irot` box payload is a single byte whose two LSBs encode:
///   0 = 0 deg, 1 = 90 deg CCW (= 270 deg CW), 2 = 180 deg, 3 = 270 deg CCW (= 90 deg CW)
fn isobmff_irot_rotation(data: &[u8]) -> i32 {
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let size =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let fcc = &data[pos + 4..pos + 8];
        if fcc == b"irot" && pos + 9 <= data.len() {
            return match data[pos + 8] & 0x03 {
                1 => 270,
                2 => 180,
                3 => 90,
                _ => 0,
            };
        }
        // Recurse into container boxes that may contain irot.
        // meta and iinf are FullBoxes with a 4-byte version/flags after the header.
        let is_full_box = matches!(fcc, b"meta" | b"iinf");
        let hdr = if is_full_box { 12 } else { 8 };
        if matches!(
            fcc,
            b"moov"
                | b"trak"
                | b"mdia"
                | b"minf"
                | b"stbl"
                | b"meta"
                | b"iinf"
                | b"ipco"
                | b"iprp"
                | b"dinf"
        ) {
            let inner_start = pos + hdr;
            let inner_end = if size >= hdr { (pos + size).min(data.len()) } else { data.len() };
            if inner_start < inner_end {
                let r = isobmff_irot_rotation(&data[inner_start..inner_end]);
                if r != 0 {
                    return r;
                }
            }
        }
        if size < 8 {
            break;
        }
        pos += size;
    }
    0
}
