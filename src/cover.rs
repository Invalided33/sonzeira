//! Chooses the size of artwork, turns it into pixels and finds its main colour.

use crate::theme;
use egui::{Color32, ColorImage, Rgba};
use std::simd::{StdFloat, prelude::*};
use std::sync::LazyLock;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};

/// A link to the same artwork that looks sharp on this many pixels, where the
/// one at hand does not. The catalog and YouTube Music both name the size in
/// their links. Videos only have one that is larger, and a few lack it.
pub fn sharper(url: &str, pixels: f32) -> Option<String> {
    // Links from lists have about the first size. The catalog has all of these
    // ready, and takes up to a second to draw any other.
    const SIZES: [u32; 4] = [250, 500, 1000, 1200];
    // Enlarged this little, a picture still looks sharp.
    let enough = |size: &u32| *size as f32 * 1.15 >= pixels;
    let size = SIZES.into_iter().find(enough).unwrap_or(1200);
    if size == SIZES[0] {
        return None;
    }
    if let Some(rest) = url.strip_prefix("https://i.ytimg.com/vi/") {
        let (video, _) = rest.split_once('/')?;
        return Some(format!("https://i.ytimg.com/vi/{video}/maxresdefault.jpg"));
    }
    if let Some((base, _)) = url.rsplit_once("=w") {
        return Some(format!("{base}=w{size}-h{size}-l90-rj"));
    }
    let (base, file) = url.rsplit_once('/')?;
    let (old, format) = file.split_once('-')?;
    let (width, height) = old.split_once('x')?;
    let is_size = width == height && width.parse::<u32>().is_ok();
    is_size.then(|| format!("{base}/{size}x{size}-{format}"))
}

/// Artwork, decoded off the UI thread.
pub struct Cover {
    pub image: ColorImage,
    /// As downloaded, for the Android notification.
    pub bytes: bytes::Bytes,
    pub tint: Color32,
}

impl Cover {
    /// `None` if it is not a picture.
    pub fn decode(bytes: bytes::Bytes) -> Option<Self> {
        let image = decode_jpeg(&bytes).or_else(|| decode_any(&bytes))?;
        let tint = tint(&image);
        Some(Self { image, bytes, tint })
    }
}

/// Nearly all covers are JPEG. This decoder uses AVX2 or NEON and writes the
/// pixels just as the screen wants them.
pub fn decode_jpeg(bytes: &[u8]) -> Option<ColorImage> {
    let options = DecoderOptions::default()
        .set_strict_mode(false)
        .jpeg_set_out_colorspace(ColorSpace::RGBA);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(bytes), options);
    decoder.decode_headers().ok()?;
    let (width, height) = decoder.dimensions()?;
    let mut pixels = bytemuck::zeroed_vec::<Color32>(width * height);
    decoder
        .decode_into(bytemuck::cast_slice_mut(&mut pixels))
        .ok()?;
    Some(ColorImage::new([width, height], pixels))
}

fn decode_any(bytes: &[u8]) -> Option<ColorImage> {
    let image = image::load_from_memory(bytes).ok()?.into_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    Some(ColorImage::from_rgba_unmultiplied(size, &image))
}

/// The brightness of each value that a pixel can have. Working it out takes a
/// power, which is slow.
static LINEAR: LazyLock<[f32; 256]> =
    LazyLock::new(|| std::array::from_fn(|value| Rgba::from(Color32::from_gray(value as u8)).r()));

/// The strongest colour of a cover, dark enough for white and grey text.
pub fn tint(cover: &ColorImage) -> Color32 {
    // Sum the pixels of each hue, weighted by how vivid they are. Most covers
    // show faces, whose large and pale areas would win otherwise.
    const HUES: usize = 24;
    let mut hues = [f32x4::splat(0.0); HUES];
    let step = (cover.pixels.len() / 4096).max(1);
    let samples = cover.pixels.len().div_ceil(step);
    let linear = &*LINEAR;
    for start in (0..samples).step_by(8) {
        // Black ones after the end of the picture count for nothing.
        let pixels: [_; 8] = std::array::from_fn(|i| {
            let pixel = cover.pixels.get((start + i) * step);
            pixel.map_or([0.0; 3], |p| {
                [p.r(), p.g(), p.b()].map(|v| linear[usize::from(v)])
            })
        });
        let [r, g, b] =
            std::array::from_fn(|part| f32x8::from_array(pixels.map(|color| color[part])));
        let (zero, one) = (f32x8::splat(0.0), f32x8::splat(1.0));
        let (value, least) = (r.simd_max(g).simd_max(b), r.simd_min(g).simd_min(b));
        let range = value - least;
        // Grey has no hue. Its weight of zero does not count anywhere.
        let sixth = one / (range.simd_eq(zero).select(one, range) * f32x8::splat(6.0));
        let from_blue = (r - g) * sixth + f32x8::splat(2.0 / 3.0);
        let from_green = (b - r) * sixth + f32x8::splat(1.0 / 3.0);
        let from_red = (g - b) * sixth;
        let hue = value.simd_eq(g).select(from_green, from_blue);
        let hue = value.simd_eq(r).select(from_red, hue);
        let hue = hue.simd_lt(zero).select(hue + one, hue) * f32x8::splat(HUES as f32);
        let hue = hue.cast::<i32>().to_array();
        let vivid = range / value.simd_eq(zero).select(one, value);
        let vivid = (vivid * vivid * value.sqrt()).to_array();
        for ((hue, vivid), [r, g, b]) in hue.into_iter().zip(vivid).zip(pixels) {
            let color = f32x4::from_array([r, g, b, 1.0]);
            hues[hue as usize % HUES] += color * f32x4::splat(vivid);
        }
    }
    // A colour can lie across the border between two hues.
    let [r, g, b, weight] = (0..HUES)
        .map(|hue| (hues[(hue + HUES - 1) % HUES] + hues[hue] + hues[(hue + 1) % HUES]).to_array())
        .max_by(|a, b| a[3].total_cmp(&b[3]))
        .unwrap_or_default();
    if weight < samples as f32 * 0.01 {
        return theme::BG_ELEV;
    }
    let luminance = (0.2126 * r + 0.7152 * g + 0.0722 * b) / weight;
    let scale = luminance.clamp(0.03, 0.07) / luminance.max(1e-4);
    let grey = luminance * scale;
    let [r, g, b] = [r, g, b].map(|sum| egui::lerp(grey..=sum / weight * scale, 0.85).min(1.0));
    Rgba::from_rgb(r, g, b).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artwork_is_as_large_as_the_screen_needs() {
        let deezer = |size| {
            format!("https://cdn-images.dzcdn.net/images/cover/ab12/{size}-000000-80-0-0.jpg")
        };
        let list = deezer("250x250");
        // A row, an album of the home page and its own page on a dense
        // phone, the player and a very large window.
        for (pixels, size) in [
            (129.0, None),
            (280.0, None),
            (405.0, Some("500x500")),
            (495.0, Some("500x500")),
            (967.0, Some("1000x1000")),
            (3000.0, Some("1200x1200")),
        ] {
            assert_eq!(sharper(&list, pixels), size.map(deezer), "{pixels}");
        }
        assert_eq!(
            sharper(
                "https://yt3.googleusercontent.com/R_c=jQ-w=w302-h302-l90-rj",
                900.0
            ),
            Some("https://yt3.googleusercontent.com/R_c=jQ-w=w1000-h1000-l90-rj".into())
        );
        assert_eq!(
            sharper(
                "https://i.ytimg.com/vi/fHI8X4OXluQ/hqdefault.jpg?sqp=-oa&rs=AM",
                900.0
            ),
            Some("https://i.ytimg.com/vi/fHI8X4OXluQ/maxresdefault.jpg".into())
        );
        assert_eq!(sharper("https://api.deezer.com/album/1/image", 900.0), None);
    }

    /// A picture with every hue in it, and some noise.
    fn picture(size: usize) -> ColorImage {
        let pixels = (0..size * size).map(|i| {
            let (x, y) = (
                (i % size) as f32 / size as f32,
                (i / size) as f32 / size as f32,
            );
            let noise = (i * 7919 % 31) as f32 / 310.0;
            egui::epaint::Hsva::new(x, y, (1.0 - x * y - noise).max(0.0), 1.0).into()
        });
        ColorImage::new([size, size], pixels.collect())
    }

    /// The loop that the one above replaces.
    fn plain_tint(cover: &ColorImage) -> Color32 {
        const HUES: usize = 24;
        let mut hues = [[0.0f32; 4]; HUES];
        let step = (cover.pixels.len() / 4096).max(1);
        for &pixel in cover.pixels.iter().step_by(step) {
            let hsva = egui::epaint::Hsva::from(pixel);
            let vivid = hsva.s * hsva.s * hsva.v.sqrt();
            let color = Rgba::from(pixel);
            let hue = &mut hues[(hsva.h * HUES as f32) as usize % HUES];
            for (sum, part) in hue.iter_mut().zip([color.r(), color.g(), color.b(), 1.0]) {
                *sum += part * vivid;
            }
        }
        let around = |hue: usize| {
            let near = [hue + HUES - 1, hue, hue + 1].map(|hue| hues[hue % HUES]);
            std::array::from_fn(|part| near.iter().map(|sums| sums[part]).sum())
        };
        let [r, g, b, weight]: [f32; 4] = (0..HUES)
            .map(around)
            .max_by(|a: &[f32; 4], b| a[3].total_cmp(&b[3]))
            .unwrap_or_default();
        let samples = cover.pixels.len().div_ceil(step) as f32;
        if weight < samples * 0.01 {
            return theme::BG_ELEV;
        }
        let luminance = (0.2126 * r + 0.7152 * g + 0.0722 * b) / weight;
        let scale = luminance.clamp(0.03, 0.07) / luminance.max(1e-4);
        let grey = luminance * scale;
        let [r, g, b] = [r, g, b].map(|sum| egui::lerp(grey..=sum / weight * scale, 0.85).min(1.0));
        Rgba::from_rgb(r, g, b).into()
    }

    fn distance(a: Color32, b: Color32) -> u8 {
        let parts = a.to_array().into_iter().zip(b.to_array());
        parts.map(|(a, b)| a.abs_diff(b)).max().unwrap()
    }

    #[test]
    fn the_tint_is_the_one_of_the_plain_loop() {
        for size in [1, 3, 50, 64, 65, 250, 301] {
            let picture = picture(size);
            let (tint, plain) = (tint(&picture), plain_tint(&picture));
            assert!(distance(tint, plain) <= 1, "{size}: {tint:?} {plain:?}");
        }
        for color in [Color32::BLACK, Color32::WHITE, Color32::RED, Color32::BLUE] {
            let picture = ColorImage::filled([9, 9], color);
            assert!(
                distance(tint(&picture), plain_tint(&picture)) <= 1,
                "{color:?}"
            );
        }
    }

    #[test]
    fn text_reads_well_on_any_cover() {
        let luminance = |color: Color32| {
            let c = Rgba::from(color);
            0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b()
        };
        for r in [0, 40, 128, 255] {
            for g in [0, 40, 128, 255] {
                for b in [0, 40, 128, 255] {
                    let cover = ColorImage::filled([8, 8], Color32::from_rgb(r, g, b));
                    let tint = tint(&cover);
                    let contrast = (luminance(theme::TEXT_DIM) + 0.05) / (luminance(tint) + 0.05);
                    assert!(contrast > 4.0, "{r} {g} {b} -> {tint:?}: {contrast}");
                }
            }
        }
    }

    #[test]
    fn a_vivid_detail_colours_a_grey_cover() {
        let mut cover = ColorImage::filled([100, 100], Color32::from_gray(90));
        assert_eq!(tint(&cover), theme::BG_ELEV);
        for y in 10..30 {
            for x in 0..100 {
                cover[(x, y)] = Color32::from_rgb(220, 20, 30);
            }
        }
        let tint = tint(&cover);
        assert!(
            tint.r() > 2 * tint.g() && tint.r() > 2 * tint.b(),
            "{tint:?}"
        );
    }

    #[test]
    fn covers_of_any_kind_have_the_right_pixels() {
        use image::{DynamicImage, ImageFormat, RgbImage};
        let picture = picture(75);
        let rgb = picture.pixels.iter().flat_map(|p| [p.r(), p.g(), p.b()]);
        let color = DynamicImage::from(RgbImage::from_raw(75, 75, rgb.collect()).unwrap());
        let grey = DynamicImage::from(color.to_luma8());
        for (image, format, tolerance) in [
            (&color, ImageFormat::Jpeg, 3),
            (&grey, ImageFormat::Jpeg, 3),
            (&color, ImageFormat::Png, 0),
        ] {
            let mut file = std::io::Cursor::new(Vec::new());
            image.write_to(&mut file, format).unwrap();
            let bytes = bytes::Bytes::from(file.into_inner());
            // What another decoder makes of the same file.
            let expected = image::load_from_memory(&bytes).unwrap().into_rgba8();
            let cover = Cover::decode(bytes.clone()).unwrap();
            assert_eq!((cover.image.size, &cover.bytes), ([75, 75], &bytes));
            for (pixel, expected) in cover.image.pixels.iter().zip(expected.pixels()) {
                let [r, g, b, a] = expected.0;
                let expected = Color32::from_rgba_premultiplied(r, g, b, a);
                assert!(distance(*pixel, expected) <= tolerance, "{format:?}");
            }
        }
        assert!(Cover::decode(bytes::Bytes::from_static(b"<html>not found</html>")).is_none());
    }
}
