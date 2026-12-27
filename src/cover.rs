//! Chooses the size of artwork, turns it into pixels and finds its main colour.

use crate::theme;
use egui::{Color32, ColorImage, Rgba, Vec2, vec2};
use std::fmt::Write as _;
use std::simd::{StdFloat, prelude::*};
use std::sync::LazyLock;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::{colorspace::ColorSpace, options::DecoderOptions};

/// Enlarged this little, a picture still looks sharp.
const TOLERANCE: f32 = 1.15;

/// How artwork gets into a place that has another shape.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    /// All of it can be seen, and the rest of the place stays free. The stills
    /// of videos often say something up to their edges.
    Whole,
    /// It covers the place, which cuts off what is too much of it.
    Fill,
}

impl Fit {
    /// How much a picture of this size grows on its way into the place.
    pub fn zoom(self, picture: Vec2, place: Vec2) -> f32 {
        let zoom = place / picture;
        match self {
            Self::Whole => zoom.min_elem(),
            Self::Fill => zoom.max_elem(),
        }
    }
}

/// A link to the same artwork that looks sharp in a place of this size in
/// pixels, where the one at hand does not. The catalog and Google both name the
/// size in their links. Videos only have one still that is larger, and a few
/// lack it.
///
/// Every frame needs the link again, so it is written over the one before.
pub fn sharper<'a>(url: &str, place: Vec2, fit: Fit, link: &'a mut String) -> Option<&'a str> {
    link.clear();
    let zoom = |size: Vec2| fit.zoom(size, place);
    const STILLS: &str = "https://i.ytimg.com/vi/";
    if let Some(rest) = url.strip_prefix(STILLS) {
        let (video, _) = rest.split_once('/')?;
        // Lists have stills of about this size.
        if zoom(vec2(400.0, 225.0)) <= TOLERANCE {
            return None;
        }
        link.extend([STILLS, video, "/maxresdefault.jpg"]);
        return Some(link);
    }
    if let Some((base, format)) = url.rsplit_once('=')
        && let Some(size) = google_size(format)
    {
        let zoom = zoom(size);
        if zoom <= TOLERANCE {
            return None;
        }
        let factor = step(&[250, 500, 1000, 2000], size.x * zoom) as f32 / size.x;
        link.push_str(base);
        for (i, part) in format.split('-').enumerate() {
            link.push(if i == 0 { '=' } else { '-' });
            match google_length(part) {
                Some((side, length)) => write!(link, "{side}{:.0}", length * factor).ok()?,
                None => link.push_str(part),
            }
        }
        return Some(link);
    }
    // The catalog takes up to a second to draw a size that it does not have.
    let (base, file) = url.rsplit_once('/')?;
    let (old, format) = file.split_once('-')?;
    let (width, height) = old.split_once('x')?;
    let size = width.parse().ok().filter(|_| width == height)?;
    let zoom = zoom(Vec2::splat(size));
    if zoom <= TOLERANCE {
        return None;
    }
    let size = step(&[250, 500, 1000, 1200], size * zoom);
    write!(link, "{base}/{size}x{size}-{format}").ok()?;
    Some(link)
}

/// The smallest of these sizes that is large enough, or the largest one.
fn step(sizes: &[u32], pixels: f32) -> u32 {
    let enough = |size: &&u32| **size as f32 * TOLERANCE >= pixels;
    let step = sizes.iter().find(enough).or(sizes.last());
    step.copied().unwrap_or_default()
}

/// Google draws a picture the way that the end of its link says, such as
/// `w302-h302-l90-rj`, or `s96-c-k` for a square.
fn google_size(format: &str) -> Option<Vec2> {
    let length = |wanted| {
        let mut lengths = format.split('-').filter_map(google_length);
        lengths.find_map(|(side, length)| (side == wanted).then_some(length))
    };
    let square = || length('s').map(Vec2::splat);
    let size = length('w').zip(length('h')).map(Vec2::from);
    size.or_else(square).filter(|size| size.min_elem() > 0.0)
}

fn google_length(part: &str) -> Option<(char, f32)> {
    let side = part.chars().next().filter(|c| "whs".contains(*c))?;
    let digits = &part[1..];
    let is_number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    Some((side, digits.parse().ok().filter(|_| is_number)?))
}

/// Artwork, decoded off the UI thread.
pub struct Cover {
    pub image: ColorImage,
    /// As it arrived.
    pub file: bytes::Bytes,
    pub tint: Color32,
}

impl Cover {
    /// `None` if it is not a picture.
    pub fn decode(file: bytes::Bytes) -> Option<Self> {
        let image = decode_jpeg(&file).or_else(|| decode_any(&file))?;
        let tint = tint(&image);
        Some(Self { image, file, tint })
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
    let cover = cover.pixels();
    let step = (cover.len() / 4096).max(1);
    let samples = cover.len().div_ceil(step);
    let linear = &*LINEAR;
    for start in (0..samples).step_by(8) {
        // Black ones after the end of the picture count for nothing.
        let pixels: [_; 8] = std::array::from_fn(|i| {
            let pixel = cover.get((start + i) * step);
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
        // What was there before must not get in the way.
        let mut link = String::from("https://cdn-images.dzcdn.net");
        let mut sharper =
            |url: &str, place, fit| sharper(url, place, fit, &mut link).map(str::to_owned);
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
            let sharper = sharper(&list, Vec2::splat(pixels), Fit::Whole);
            assert_eq!(sharper, size.map(deezer), "{pixels}");
        }

        let google = |format| format!("https://yt3.googleusercontent.com/R_c=jQ-w={format}");
        // An album, an artist, a channel and the banner of an artist, which
        // fills the width of the screen and is cut at both sides.
        for (format, place, expected) in [
            (
                "w302-h302-l90-rj",
                (900.0, 900.0),
                Some("w1000-h1000-l90-rj"),
            ),
            ("w302-h302-l90-rj", (340.0, 340.0), None),
            ("w120-h120-l90-rj", (130.0, 130.0), None),
            ("w120-h120-l90-rj", (375.0, 375.0), Some("w500-h500-l90-rj")),
            (
                "s96-c-k-c0x00ffffff-no-rj",
                (250.0, 250.0),
                Some("s250-c-k-c0x00ffffff-no-rj"),
            ),
            (
                "w540-h225-p-l90-rj",
                (924.0, 473.0),
                Some("w1000-h417-p-l90-rj"),
            ),
            ("w1400-h583-p-l90-rj", (924.0, 473.0), None),
        ] {
            let place = Vec2::from(place);
            let expected = expected.map(google);
            let sharper = sharper(&google(format), place, Fit::Fill);
            assert_eq!(sharper, expected, "{format}");
        }

        let still = "https://i.ytimg.com/vi/fHI8X4OXluQ/hqdefault.jpg?sqp=-oa&rs=AM";
        let large = "https://i.ytimg.com/vi/fHI8X4OXluQ/maxresdefault.jpg";
        let whole = Vec2::splat(900.0);
        assert_eq!(sharper(still, whole, Fit::Whole).as_deref(), Some(large));
        assert_eq!(sharper(still, vec2(440.0, 247.0), Fit::Whole), None);
        // It takes less than half of a square where nothing is cut off.
        let mut card = |fit| sharper(still, Vec2::splat(420.0), fit);
        assert_eq!(card(Fit::Whole), None);
        assert_eq!(card(Fit::Fill).as_deref(), Some(large));
        // The covers of podcasts are signed. Another size would be refused.
        for link in [
            "https://i.ytimg.com/pl_c/PLa=w/studio_square_thumbnail.jpg?sqp=CO&rs=w2-h2x",
            "https://i.ytimg.com/pl_c/PLa/studio_square_thumbnail.jpg?sqp=CO&rs=AOn4-w9",
            "https://api.deezer.com/album/1/image",
        ] {
            assert_eq!(sharper(link, whole, Fit::Whole), None);
        }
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
        let cover = cover.pixels();
        let step = (cover.len() / 4096).max(1);
        for &pixel in cover.iter().step_by(step) {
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
        let samples = cover.len().div_ceil(step) as f32;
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
                    for text in [theme::TEXT_DIM, theme::HEARD] {
                        let contrast = (luminance(text) + 0.05) / (luminance(tint) + 0.05);
                        assert!(contrast > 4.0, "{text:?} on {tint:?}: {contrast}");
                    }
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
        let rgb = picture.pixels().iter().flat_map(|p| [p.r(), p.g(), p.b()]);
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
            assert_eq!((cover.image.resolution(), &cover.file), ([75, 75], &bytes));
            for (pixel, expected) in cover.image.pixels().iter().zip(expected.pixels()) {
                let [r, g, b, a] = expected.0;
                let expected = Color32::from_rgba_premultiplied(r, g, b, a);
                assert!(distance(*pixel, expected) <= tolerance, "{format:?}");
            }
        }
        assert!(Cover::decode(bytes::Bytes::from_static(b"<html>not found</html>")).is_none());
    }
}
