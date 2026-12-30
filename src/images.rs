//! Lossy image recompression: lowers the resolution of images far above the target and
//! re-encodes them as JPEG at the lowest quality that still looks like the original.

use std::collections::{BTreeMap, HashMap, HashSet};

use clap::ValueEnum;
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use lopdf::content::Content;
use lopdf::{Dictionary, Document, Object, ObjectId, Stream};
use rayon::prelude::*;
use zune_jpeg::JpegDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use crate::pdf::{deflate, inflate, unpack};
use crate::visual::{self, Limits};
use crate::{jpeg, png};

/// What may happen to embedded images, from best to smallest.
#[derive(Clone, Copy, Debug, Default, PartialEq, ValueEnum)]
pub enum ImageMode {
    /// Leave every pixel as it is.
    #[default]
    Keep,
    /// About 200 dpi, close to the original even when zoomed in.
    #[value(name = "200dpi")]
    Dpi200,
    /// About 150 dpi, looks the same at normal size.
    #[value(name = "150dpi")]
    Dpi150,
    /// About 100 dpi, slightly blurry.
    #[value(name = "100dpi")]
    Dpi100,
    /// About 75 dpi, blurry, smallest files.
    #[value(name = "75dpi")]
    Dpi75,
}

/// Key noting the resolution images were recompressed for. Doing it again would lose more quality.
const DONE: &str = "PdfCompressorDpi";

/// Number and total size of the images left alone for each reason.
pub type Skipped = BTreeMap<&'static str, (usize, u64)>;

/// Replace images whose recompressed version is at least 10% smaller.
pub fn shrink(doc: &mut Document, mode: ImageMode) -> Skipped {
    let (dpi, limits) = match mode {
        ImageMode::Keep => return Skipped::new(),
        ImageMode::Dpi200 => (200.0, visual::STRICT),
        ImageMode::Dpi150 => (150.0, visual::RELAXED),
        ImageMode::Dpi100 => (100.0, visual::ROUGH),
        ImageMode::Dpi75 => (75.0, visual::ROUGHEST),
    };
    let shown = shown_images(doc);
    let results: Vec<_> = doc
        .objects
        .par_iter()
        .filter_map(|(&id, object)| {
            let image = object.as_stream().ok()?;
            let kind = image.dict.get(b"Subtype").and_then(Object::as_name);
            let is_image = kind.is_ok_and(|kind| kind == b"Image");
            is_image
                .then(|| {
                    let shown = shown.as_ref().ok_or("on pages that can't be read")?;
                    let shown = shown
                        .get(&id)
                        .ok_or("can't be resized safely, e.g. because annotations or patterns also use them")?;
                    let done = image.dict.get(DONE.as_bytes()).and_then(Object::as_float);
                    if done.is_ok_and(|done| f64::from(done) <= dpi) {
                        return Err("already recompressed before");
                    }
                    let scale = dpi * shown.inch_per_px;
                    if shown.is_mask {
                        shrink_mask(doc, image, scale, &limits)
                    } else {
                        shrink_colors(doc, image, scale, &limits)
                    }
                })
                .map(|result| (id, image.content.len() as u64, result))
        })
        .collect();
    let mut skipped = Skipped::new();
    for (id, size, result) in results {
        match result {
            Ok(mut stream) => {
                stream.dict.set(DONE, dpi as i64);
                doc.objects.insert(id, Object::Stream(stream));
            }
            Err(reason) => {
                let (count, total) = skipped.entry(reason).or_default();
                *count += 1;
                *total += size;
            }
        }
    }
    skipped
}

// === Finding out how large images are shown ===

type Matrix = [f64; 6];

fn concat(inner: Matrix, outer: Matrix) -> Matrix {
    let [a, b, c, d, e, f] = inner;
    let [oa, ob, oc, od, oe, of] = outer;
    [
        a * oa + b * oc,
        a * ob + b * od,
        c * oa + d * oc,
        c * ob + d * od,
        e * oa + f * oc + oe,
        e * ob + f * od + of,
    ]
}

fn matrix(operands: &[Object]) -> Option<Matrix> {
    let numbers = operands
        .iter()
        .map(|num| num.as_float().ok().map(f64::from));
    numbers.collect::<Option<Vec<_>>>()?.try_into().ok()
}

#[derive(Default)]
struct Shown {
    /// At the largest size it's shown at.
    inch_per_px: f64,
    /// Sets the transparency of another image.
    is_mask: bool,
}

struct Walker<'a> {
    doc: &'a Document,
    shown: HashMap<ObjectId, Shown>,
    forms: HashSet<ObjectId>,
    n_draws: usize,
    forgotten: HashSet<ObjectId>,
}

// Every image whose uses are all known, including soft masks. None if a page can't be read.
fn shown_images(doc: &Document) -> Option<HashMap<ObjectId, Shown>> {
    let mut walker = Walker {
        doc,
        shown: HashMap::new(),
        forms: HashSet::new(),
        n_draws: 0,
        forgotten: HashSet::new(),
    };
    for page in doc.page_iter() {
        let unit = inherited(doc, page, b"UserUnit")
            .and_then(|unit| unit.as_float().ok())
            .map_or(1.0, f64::from);
        let resources = inherited(doc, page, b"Resources").and_then(|res| res.as_dict().ok());
        let mut content = Vec::new();
        for id in doc.get_page_contents(page) {
            let part = doc.get_object(id).and_then(Object::as_stream);
            content.extend(unpack(part.ok()?)?);
            content.push(b'\n');
        }
        let scale = unit / 72.0;
        let base = [scale, 0.0, 0.0, scale, 0.0, 0.0];
        walker.visit(&content, resources, base, 0)?;
    }
    for (id, object) in &doc.objects {
        // draws images but isn't part of a page's content, e.g. a pattern
        let is_unwalked = object
            .as_stream()
            .is_ok_and(|stream| stream.dict.has(b"Resources"))
            && !walker.forms.contains(id);
        walker.forget(object, is_unwalked);
    }
    Some(walker.shown)
}

pub fn resolve<'a>(doc: &'a Document, object: Option<&'a Object>) -> Option<&'a Object> {
    doc.dereference(object?).ok().map(|(_, object)| object)
}

// A page attribute, looked up in parent nodes if the page doesn't set it.
fn inherited<'a>(doc: &'a Document, page: ObjectId, key: &[u8]) -> Option<&'a Object> {
    let mut node = doc.get_dictionary(page).ok()?;
    for _ in 0..100 {
        if let Some(value) = resolve(doc, node.get(key).ok()) {
            return Some(value);
        }
        node = resolve(doc, node.get(b"Parent").ok())?.as_dict().ok()?;
    }
    None
}

fn soft_mask(doc: &Document, image: ObjectId) -> Option<(ObjectId, &Dictionary)> {
    let image = &doc.get_object(image).ok()?.as_stream().ok()?.dict;
    let id = image.get(b"SMask").ok()?.as_reference().ok()?;
    Some((id, &doc.get_object(id).ok()?.as_stream().ok()?.dict))
}

impl Walker<'_> {
    // None if the content can't be understood, so image sizes are unknown.
    fn visit(
        &mut self,
        content: &[u8],
        resources: Option<&Dictionary>,
        base: Matrix,
        depth: u8,
    ) -> Option<()> {
        let (doc, mut ctm, mut stack) = (self.doc, base, Vec::new());
        for op in Content::decode(content).ok()?.operations {
            match op.operator.as_str() {
                "q" => stack.push(ctm),
                "Q" => ctm = stack.pop().unwrap_or(ctm),
                "cm" => ctm = concat(matrix(&op.operands)?, ctm),
                "Do" => {
                    let name = op.operands.first()?.as_name().ok()?;
                    let dict = resolve(doc, resources.and_then(|res| res.get(b"XObject").ok()));
                    let Some(Ok(id)) = dict
                        .and_then(|dict| dict.as_dict().ok()?.get(name).ok())
                        .map(Object::as_reference)
                    else {
                        continue;
                    };
                    let stream = doc.get_object(id).ok()?.as_stream().ok()?;
                    match stream.dict.get(b"Subtype").and_then(Object::as_name) {
                        Ok(b"Image") => {
                            if let Some((mask_id, mask)) = soft_mask(doc, id) {
                                let shown = self.record(mask_id, mask, ctm)?;
                                shown.is_mask = true;
                                if mask.has(b"Matte") {
                                    // ties the mask's pixels to the image's, so keep both
                                    shown.inch_per_px = f64::INFINITY;
                                    continue;
                                }
                            }
                            self.record(id, &stream.dict, ctm)?;
                        }
                        Ok(b"Form") => {
                            // forms that draw each other can take forever
                            self.n_draws += 1;
                            if depth > 20 || self.n_draws > 1_000_000 {
                                return None;
                            }
                            self.forms.insert(id);
                            let own = resolve(doc, stream.dict.get(b"Resources").ok());
                            let own = own.and_then(|res| res.as_dict().ok()).or(resources);
                            let form = resolve(doc, stream.dict.get(b"Matrix").ok());
                            let form = match form {
                                Some(form) => concat(matrix(form.as_array().ok()?)?, ctm),
                                None => ctm,
                            };
                            let content = unpack(stream)?;
                            self.visit(&content, own, form, depth + 1)?;
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        Some(())
    }

    fn record(
        &mut self,
        id: ObjectId,
        image: &Dictionary,
        [a, b, c, d, ..]: Matrix,
    ) -> Option<&mut Shown> {
        let (width, height) = dimensions(image)?;
        let inch_per_px = (a.hypot(b) / width as f64).max(c.hypot(d) / height as f64);
        let shown = self.shown.entry(id).or_default();
        shown.inch_per_px = shown.inch_per_px.max(inch_per_px);
        Some(shown)
    }

    // Drop images that annotations, Type 3 fonts, soft mask groups or anything else that wasn't
    // walked (`is_unwalked`) also draw, since they may be shown larger there.
    fn forget(&mut self, object: &Object, is_unwalked: bool) {
        let dict = match object {
            Object::Reference(id) if is_unwalked && self.forgotten.insert(*id) => {
                self.shown.remove(id);
                if let Ok(object) = self.doc.get_object(*id) {
                    self.forget(object, true);
                }
                return;
            }
            Object::Array(items) => {
                for item in items {
                    self.forget(item, is_unwalked);
                }
                return;
            }
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
            _ => return,
        };
        let is_unwalked = is_unwalked || dict.has(b"CharProcs");
        for (key, value) in dict {
            let is_group = key == b"G" && dict.has(b"S");
            self.forget(value, is_unwalked || is_group || key == b"AP");
        }
    }
}

// === Recompressing one image ===

pub fn dimensions(image: &Dictionary) -> Option<(usize, usize)> {
    let side = |key| image.get(key).ok()?.as_i64().ok()?.try_into().ok();
    let (width, height): (usize, usize) = (side(b"Width")?, side(b"Height")?);
    // the upper limit keeps sizes in bytes from overflowing
    let is_valid = (1..1 << 30).contains(&width.checked_mul(height)?);
    is_valid.then_some((width, height))
}

/// 8-bit pixels with 1 (gray), 3 (RGB) or 4 (CMYK) channels, in the PDF's own color space.
#[derive(Clone)]
pub struct Pixels {
    pub width: usize,
    pub height: usize,
    pub channels: usize,
    pub data: Vec<u8>,
}

pub enum Colors<'a> {
    Direct(usize),
    /// Base color space, its channel count and the palette in it.
    Palette(&'a Object, usize, Vec<u8>),
}

pub fn colors<'a>(doc: &'a Document, space: &'a Object) -> Option<Colors<'a>> {
    if let Ok([kind, base, _, palette]) = resolve(doc, Some(space))?.as_array().map(Vec::as_slice)
        && matches!(resolve(doc, Some(kind))?.as_name(), Ok(b"Indexed"))
    {
        let palette = match resolve(doc, Some(palette))? {
            Object::String(bytes, _) => bytes.clone(),
            Object::Stream(stream) => unpack(stream)?,
            _ => return None,
        };
        return Some(Colors::Palette(base, channels(doc, base)?, palette));
    }
    channels(doc, space).map(Colors::Direct)
}

// How many channels a color space without a palette has.
fn channels(doc: &Document, space: &Object) -> Option<usize> {
    let space = resolve(doc, Some(space))?;
    if let Ok(name) = space.as_name() {
        return match name {
            b"DeviceGray" => Some(1),
            b"DeviceRGB" => Some(3),
            b"DeviceCMYK" => Some(4),
            _ => None,
        };
    }
    let parts = space.as_array().ok()?;
    match resolve(doc, parts.first())?.as_name().ok()? {
        b"CalGray" => Some(1),
        b"CalRGB" => Some(3),
        b"ICCBased" => {
            let profile = resolve(doc, parts.get(1))?.as_stream().ok()?;
            let channels = profile.dict.get(b"N").ok()?.as_i64().ok()?;
            matches!(channels, 1 | 3 | 4).then_some(channels as usize)
        }
        _ => None,
    }
}

const SMALL: &str = "already small enough";
const VISIBLE: &str = "would visibly change";
const ONE_BIT: &str = "1 bit per pixel, so only compressed without loss";
const UNUSUAL_COLORS: &str = "unusual color space";
const UNUSUAL_ENCODING: &str = "unusual or damaged encoding";

// `scale` is the target resolution over the image's own. Errors say why the image stays.
fn shrink_colors(
    doc: &Document,
    image: &Stream,
    scale: f64,
    limits: &Limits,
) -> Result<Stream, &'static str> {
    let dict = &image.dict;
    let is_stencil = matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true)));
    if is_stencil || matches!(dict.get(b"BitsPerComponent"), Ok(Object::Integer(1))) {
        return Err(ONE_BIT);
    }
    if image.content.len() < 4000 {
        return Err(SMALL);
    }
    // an array in /Mask makes exact colors transparent, which JPEG can't keep
    if resolve(doc, dict.get(b"Mask").ok()).is_some_and(|mask| mask.as_array().is_ok()) {
        return Err("exact colors are transparent");
    }
    let space = dict.get(b"ColorSpace").map_err(|_| UNUSUAL_COLORS)?;
    let mut new_dict = dict.clone();
    let pixels = match colors(doc, space).ok_or(UNUSUAL_COLORS)? {
        Colors::Direct(channels) => {
            let mut pixels = decode(image, channels).ok_or(UNUSUAL_ENCODING)?;
            // Photoshop stores CMYK inverted, which the visual check would misjudge
            if is_inverted(doc, dict).ok_or(UNUSUAL_COLORS)? {
                pixels
                    .data
                    .iter_mut()
                    .for_each(|value| *value = 255 - *value);
                new_dict.remove(b"Decode");
            }
            pixels
        }
        Colors::Palette(base, channels, palette) => {
            if dict.has(b"Decode") {
                return Err(UNUSUAL_COLORS);
            }
            new_dict.set("ColorSpace", base.clone());
            let indexes = decode(image, 1).ok_or(UNUSUAL_ENCODING)?;
            let color = |&idx: &u8| {
                palette.get(usize::from(idx) * channels..(usize::from(idx) + 1) * channels)
            };
            let data = indexes.data.iter().map(color);
            let data = data.collect::<Option<Vec<_>>>().ok_or(UNUSUAL_COLORS)?;
            Pixels {
                channels,
                data: data.concat(),
                ..indexes
            }
        }
    };
    let pixels = lower_resolution(pixels, scale, limits).ok_or(UNUSUAL_ENCODING)?;
    let jpeg = smallest_jpeg(&pixels, limits).ok_or(VISIBLE)?;
    if jpeg.len() * 10 > image.content.len() * 9 {
        return Err(SMALL);
    }
    new_dict.set("Filter", "DCTDecode");
    Ok(rebuild(new_dict, &pixels, jpeg))
}

// None if /Decode maps colors in any other way than keeping or inverting them.
fn is_inverted(doc: &Document, image: &Dictionary) -> Option<bool> {
    let Some(decode) = resolve(doc, image.get(b"Decode").ok()) else {
        return Some(false);
    };
    let decode = decode.as_array().ok()?.iter();
    let decode: Vec<_> = decode
        .map(|num| num.as_float().ok())
        .collect::<Option<_>>()?;
    let n_channels = decode.len() / 2;
    if decode == [0.0, 1.0].repeat(n_channels) {
        Some(false)
    } else {
        (decode == [1.0, 0.0].repeat(n_channels)).then_some(true)
    }
}

fn shrink_mask(
    doc: &Document,
    mask: &Stream,
    scale: f64,
    limits: &Limits,
) -> Result<Stream, &'static str> {
    if scale >= MAX_SCALE {
        return Err(SMALL);
    }
    let space = mask.dict.get(b"ColorSpace").ok();
    let Some(Colors::Direct(1)) = space.and_then(|space| colors(doc, space)) else {
        return Err(UNUSUAL_COLORS);
    };
    let original = decode(mask, 1).ok_or(UNUSUAL_ENCODING)?;
    let width = original.width;
    let pixels = lower_resolution(original, scale, limits).ok_or(UNUSUAL_ENCODING)?;
    if pixels.width == width {
        return Err(VISIBLE);
    }
    let mut dict = mask.dict.clone();
    dict.set("Filter", "FlateDecode");
    let mut smaller = rebuild(dict, &pixels, deflate(&pixels.data));
    png::shrink(&mut smaller, &pixels.data);
    let is_smaller = smaller.content.len() * 10 <= mask.content.len() * 9;
    is_smaller.then_some(smaller).ok_or(SMALL)
}

fn rebuild(mut dict: Dictionary, pixels: &Pixels, content: Vec<u8>) -> Stream {
    dict.set("Width", pixels.width as i64);
    dict.set("Height", pixels.height as i64);
    dict.set("BitsPerComponent", 8);
    dict.remove(b"DecodeParms");
    Stream::new(dict, content)
}

fn decode(image: &Stream, channels: usize) -> Option<Pixels> {
    let (width, height) = dimensions(&image.dict)?;
    let expected = width * height * channels;
    let pixels = match image.filters().unwrap_or_default()[..] {
        // /DecodeParms may override how the JPEG stores colors
        [b"DCTDecode"] if !image.dict.has(b"DecodeParms") => decode_jpeg(&image.content, channels)?,
        [b"FlateDecode", b"DCTDecode"] if !image.dict.has(b"DecodeParms") => {
            decode_jpeg(&inflate(&image.content)?, channels)?
        }
        // PDF readers disagree on whether /Decode applies to JPEG 2000
        [b"JPXDecode"] if !image.dict.has(b"Decode") => {
            decode_jpeg_2000(&image.content, width, height, channels)?
        }
        _ if matches!(image.dict.get(b"BitsPerComponent"), Ok(Object::Integer(8))) => {
            let mut data = unpack(image)?;
            data.truncate(expected); // PDF readers ignore extra data, too
            Pixels {
                width,
                height,
                channels,
                data,
            }
        }
        _ => return None,
    };
    let is_complete = pixels.data.len() == expected;
    (is_complete && (pixels.width, pixels.height) == (width, height)).then_some(pixels)
}

fn decode_jpeg_2000(jpeg: &[u8], width: usize, height: usize, channels: usize) -> Option<Pixels> {
    let settings = hayro_jpeg2000::DecodeSettings {
        strict: true,
        ..Default::default()
    };
    let image = hayro_jpeg2000::Image::new(jpeg, &settings).ok()?;
    let size = (image.width() as usize, image.height() as usize);
    // decoding can panic, take minutes or fill all memory at sizes that JPEG doesn't allow either
    let is_too_large = width.max(height) > usize::from(u16::MAX);
    if size != (width, height) || is_too_large || image.original_bit_depth() != 8 {
        return None;
    }
    let mut context = hayro_jpeg2000::DecoderContext::default();
    let data = image.decode(&mut context).ok()?.data_u8().ok()?;
    Some(Pixels {
        width,
        height,
        channels,
        data,
    })
}

pub fn decode_jpeg(jpeg: &[u8], channels: usize) -> Option<Pixels> {
    let space = match channels {
        1 => ColorSpace::Luma,
        3 => ColorSpace::RGB,
        _ => ColorSpace::CMYK,
    };
    let options = DecoderOptions::default()
        .set_strict_mode(true)
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        .jpeg_set_out_colorspace(space);
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    decoder.decode_headers().ok()?;
    let data = decoder.decode().ok()?;
    let info = decoder.info()?;
    if usize::from(info.components) != channels {
        return None;
    }
    let (width, height) = (usize::from(info.width), usize::from(info.height));
    Some(Pixels {
        width,
        height,
        channels,
        data,
    })
}

/// Smaller reductions in resolution blur more than they save.
const MAX_SCALE: f64 = 0.8;

// The lowest resolution of at least `scale` times the original's that keeps fine text and lines.
fn lower_resolution(pixels: Pixels, mut scale: f64, limits: &Limits) -> Option<Pixels> {
    while scale < MAX_SCALE {
        // seen at 1.5 times the target resolution, i.e. zoomed in, but not down to the grain
        let view = resize_by(&pixels, (1.5 * scale).min(0.75))?;
        let smaller = resize_by(&pixels, scale)?;
        let enlarged = resize(&smaller, view.width, view.height)?;
        if visual::looks_same(&view, &enlarged, &limits.for_resizing()) {
            return Some(smaller);
        }
        scale *= 1.5;
    }
    Some(pixels)
}

fn resize_by(pixels: &Pixels, scale: f64) -> Option<Pixels> {
    let scaled = |side: usize| ((side as f64 * scale).round() as usize).max(1);
    resize(pixels, scaled(pixels.width), scaled(pixels.height))
}

fn resize(pixels: &Pixels, width: usize, height: usize) -> Option<Pixels> {
    let kind = match pixels.channels {
        1 => PixelType::U8,
        3 => PixelType::U8x3,
        _ => PixelType::U8x4,
    };
    let from = ImageRef::new(
        pixels.width as u32,
        pixels.height as u32,
        &pixels.data,
        kind,
    )
    .ok()?;
    let mut to = Image::new(width as u32, height as u32, kind);
    let lanczos = ResizeAlg::Convolution(FilterType::Lanczos3);
    // the 4th channel is black ink, not transparency
    let options = ResizeOptions::new().resize_alg(lanczos).use_alpha(false);
    Resizer::new().resize(&from, &mut to, &options).ok()?;
    let (channels, data) = (pixels.channels, to.into_vec());
    Some(Pixels {
        width,
        height,
        channels,
        data,
    })
}

fn encode_jpeg(pixels: &Pixels, quality: u8, sampling: SamplingFactor) -> Option<Vec<u8>> {
    let mut jpeg = Vec::new();
    let mut encoder = Encoder::new(&mut jpeg, quality);
    encoder.set_sampling_factor(sampling);
    let (width, height) = (
        pixels.width.try_into().ok()?,
        pixels.height.try_into().ok()?,
    );
    let result = match pixels.channels {
        1 => encoder.encode(&pixels.data, width, height, ColorType::Luma),
        3 => encoder.encode(&pixels.data, width, height, ColorType::Rgb),
        // the encoder stores ink values inverted compared with how PDF readers decode them
        _ => {
            let inverted: Vec<u8> = pixels.data.iter().map(|ink| 255 - ink).collect();
            encoder.encode(&inverted, width, height, ColorType::CmykAsYcck)
        }
    };
    result.ok().map(|()| jpeg)
}

// Smallest JPEG without visible damage. None if even the highest quality tried shows some.
fn smallest_jpeg(pixels: &Pixels, limits: &Limits) -> Option<Vec<u8>> {
    // Storing color at half resolution saves space in photos but dulls plots and colored text
    let samplings = match pixels.channels {
        1 => &[SamplingFactor::F_1_1][..],
        _ => &[SamplingFactor::F_1_1, SamplingFactor::F_2_2],
    };
    let search = |&sampling| {
        let (mut low, mut high, mut best) = (30, 95, None);
        while low <= high {
            let quality = u8::midpoint(low, high);
            let jpeg = encode_jpeg(pixels, quality, sampling)?;
            if visual::looks_same(pixels, &decode_jpeg(&jpeg, pixels.channels)?, limits) {
                (best, high) = (Some(jpeg), quality - 1);
            } else {
                low = quality + 1;
            }
        }
        best.map(|jpeg| jpeg::repack(&jpeg).unwrap_or(jpeg))
    };
    samplings.par_iter().filter_map(search).min_by_key(Vec::len)
}

#[cfg(test)]
mod tests {
    use lopdf::dictionary;

    use super::*;

    // Smooth in one direction, fine texture in the other, different in every channel.
    fn picture(width: usize, height: usize, channels: usize) -> Pixels {
        let value = |idx: usize| {
            let (pixel, channel) = (idx / channels, idx % channels);
            let (x, y) = (pixel % width, pixel / width);
            (40 + 30 * channel + x * 90 / width + (y * y / 7) % 11) as u8
        };
        let data = (0..width * height * channels).map(value).collect();
        Pixels {
            width,
            height,
            channels,
            data,
        }
    }

    fn image(pixels: &Pixels, space: impl Into<Object>) -> Stream {
        let dict = dictionary! {
            "Subtype" => "Image", "ColorSpace" => space,
            "Width" => pixels.width as i64, "Height" => pixels.height as i64, "BitsPerComponent" => 8,
        };
        Stream::new(dict, [&pixels.data[..], b"\r\nextra"].concat())
    }

    // Shows XObjects /A, /B, ... as `content` says. Returns the document and their IDs.
    fn page<const N: usize>(xobjects: [Stream; N], content: &str) -> (Document, [ObjectId; N]) {
        let mut doc = Document::with_version("1.5");
        let ids = xobjects.map(|xobject| doc.add_object(xobject));
        let names = ["A", "B", "C"].into_iter().zip(ids.map(Object::from));
        let xobjects: Dictionary = names.collect();
        let content = doc.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
        let pages = doc.new_object_id();
        // resources are inherited from the parent, which readers must support
        let page = dictionary! { "Type" => "Page", "Parent" => pages, "Contents" => content };
        let page = doc.add_object(page);
        let resources = dictionary! { "XObject" => xobjects };
        let kids = vec![page.into()];
        doc.set_object(
            pages,
            dictionary! {
                "Type" => "Pages", "Count" => 1, "Kids" => kids, "Resources" => resources,
            },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        (doc, ids)
    }

    fn empty() -> Stream {
        Stream::new(dictionary! {}, Vec::new())
    }

    fn form(content: &str, image: ObjectId, matrix: [f64; 6]) -> Stream {
        let matrix: Vec<Object> = matrix.map(Object::from).to_vec();
        let resources = dictionary! { "XObject" => dictionary! { "A" => image } };
        let dict =
            dictionary! { "Subtype" => "Form", "Matrix" => matrix, "Resources" => resources };
        Stream::new(dict, content.as_bytes().to_vec())
    }

    fn shrunk(doc: &mut Document, id: ObjectId, mode: ImageMode) -> Stream {
        shrink(doc, mode);
        doc.get_object(id).unwrap().as_stream().unwrap().clone()
    }

    #[test]
    fn jpeg_round_trip_keeps_colors_in_every_color_space() {
        for channels in [1, 3, 4] {
            let before = picture(160, 120, channels);
            let jpeg = encode_jpeg(&before, 95, SamplingFactor::F_1_1).unwrap();
            let after = decode_jpeg(&jpeg, channels).unwrap();
            let diffs = before
                .data
                .iter()
                .zip(&after.data)
                .map(|(a, b)| a.abs_diff(*b));
            assert!(diffs.max().unwrap() <= 16, "{channels} channels");
            assert!(
                decode_jpeg(&jpeg, channels % 4 + 1).is_none(),
                "wrong channel count"
            );
        }
    }

    #[test]
    fn images_shrink_to_the_largest_size_they_are_shown_at() {
        for (content, mode, expected) in [
            // 2 in wide at 150 dpi
            ("144 0 0 72 0 0 cm /A Do", ImageMode::Dpi150, 300),
            ("144 0 0 72 0 0 cm /A Do", ImageMode::Dpi200, 400),
            // rotated by 90 degrees
            ("0 144 -72 0 0 0 cm /A Do", ImageMode::Dpi150, 300),
            // shown at 3 in, scaled in two steps, and at 2 in
            (
                "q 2 0 0 2 0 0 cm 108 0 0 54 0 0 cm /A Do Q 144 0 0 72 0 0 cm /A Do",
                ImageMode::Dpi150,
                450,
            ),
            // 550 px at 6.6 in is already below 150 dpi, so it keeps its size
            ("475 0 0 237 0 0 cm /A Do", ImageMode::Dpi150, 800),
            // not shown on any page, so its size is unknown
            ("", ImageMode::Dpi150, 800),
        ] {
            let (mut doc, [id]) = page([image(&picture(800, 400, 3), "DeviceRGB")], content);
            let after = shrunk(&mut doc, id, mode);
            assert_eq!(
                dimensions(&after.dict),
                Some((expected, expected / 2)),
                "{content}"
            );
        }
    }

    #[test]
    fn color_spaces_and_masks_survive() {
        let content = "144 0 0 72 0 0 cm /A Do";
        for (channels, space) in [(1, "DeviceGray"), (3, "DeviceRGB"), (4, "DeviceCMYK")] {
            let mut original = image(&picture(800, 400, channels), space);
            let mask = image(&picture(800, 400, 1), "DeviceGray");
            let (mut doc, [id]) = page([original.clone()], content);
            let mask = doc.add_object(mask);
            original.dict.set("SMask", mask);
            doc.set_object(id, original.clone());
            let after = shrunk(&mut doc, id, ImageMode::Dpi150);
            assert!(after.content.len() * 10 < original.content.len());
            assert_eq!(
                after.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
                space.as_bytes()
            );
            assert_eq!(after.filters().unwrap(), [b"DCTDecode"]);
            let mask = doc.get_object(mask).unwrap().as_stream().unwrap();
            assert_eq!(dimensions(&mask.dict), Some((300, 150)));
            assert_eq!(
                mask.decompressed_content().unwrap().len(),
                300 * 150,
                "mask is lossless"
            );
        }
    }

    #[test]
    fn shared_mask_keeps_the_resolution_its_largest_image_needs() {
        for content in [
            "q 144 0 0 72 0 0 cm /A Do Q 288 0 0 144 0 0 cm /B Do",
            "q 288 0 0 144 0 0 cm /B Do Q 144 0 0 72 0 0 cm /A Do",
        ] {
            let images = [1, 3].map(|channels| {
                let space = if channels == 1 {
                    "DeviceGray"
                } else {
                    "DeviceRGB"
                };
                image(&picture(800, 400, channels), space)
            });
            let (mut doc, images) = page(images, content);
            let mask = doc.add_object(image(&picture(800, 400, 1), "DeviceGray"));
            for id in images {
                let image = doc.get_object_mut(id).unwrap().as_stream_mut().unwrap();
                image.dict.set("SMask", mask);
            }
            let mask = shrunk(&mut doc, mask, ImageMode::Dpi150);
            assert_eq!(dimensions(&mask.dict), Some((600, 300)), "{content}");
        }
        // also drawn as an image, but tied to the pixels of the one it masks
        let mut mask = image(&picture(800, 400, 1), "DeviceGray");
        mask.dict.set("Matte", vec![0.into(); 3]);
        let color = image(&picture(800, 400, 3), "DeviceRGB");
        let content = "144 0 0 72 0 0 cm /A Do /B Do";
        let (mut doc, [id, mask_id]) = page([color, mask.clone()], content);
        let color = doc.get_object_mut(id).unwrap().as_stream_mut().unwrap();
        color.dict.set("SMask", mask_id);
        let color = color.clone();
        assert_eq!(shrunk(&mut doc, id, ImageMode::Dpi150), color);
        assert_eq!(*doc.get_object(mask_id).unwrap(), mask.into());
    }

    #[test]
    fn inverted_images_are_judged_by_the_colors_they_show() {
        let content = "144 0 0 72 0 0 cm /A Do";
        for (channels, space) in [(1, "DeviceGray"), (4, "DeviceCMYK")] {
            let mut pixels = picture(800, 400, channels);
            // no black ink, which inverted looks like nothing but black
            pixels.data.iter_mut().skip(3).step_by(4).for_each(|value| {
                *value = if channels == 4 { 0 } else { *value };
            });
            let (mut doc, [id]) = page([image(&pixels, space)], content);
            let expected = shrunk(&mut doc, id, ImageMode::Dpi150);
            pixels
                .data
                .iter_mut()
                .for_each(|value| *value = 255 - *value);
            let mut inverted = image(&pixels, space);
            let decode = |ranges: [i64; 2]| ranges.repeat(channels).into_iter().map(Object::from);
            inverted
                .dict
                .set("Decode", decode([1, 0]).collect::<Vec<_>>());
            let (mut doc, [id]) = page([inverted.clone()], content);
            assert_eq!(shrunk(&mut doc, id, ImageMode::Dpi150), expected, "{space}");
        }
    }

    #[test]
    fn resolution_stays_high_enough_for_hairlines() {
        // with lines 1 px wide
        let mut pixels = picture(1200, 600, 1);
        for (idx, value) in pixels.data.iter_mut().enumerate() {
            let is_line = (idx % 1200).is_multiple_of(40) || (idx / 1200).is_multiple_of(40);
            *value = if is_line { 120 } else { 255 };
        }
        let photo = picture(1200, 600, 1);
        let (dpi_600, dpi_300) = ("144 0 0 72 0 0 cm /A Do", "288 0 0 144 0 0 cm /A Do");
        for (pixels, content, mode, expected) in [
            (&photo, dpi_600, ImageMode::Dpi200, 400),
            (&pixels, dpi_600, ImageMode::Dpi200, 900),
            (&photo, dpi_300, ImageMode::Dpi150, 600),
            (&pixels, dpi_300, ImageMode::Dpi150, 900),
        ] {
            let (mut doc, [id]) = page([image(pixels, "DeviceGray")], content);
            let after = shrunk(&mut doc, id, mode);
            assert_eq!(dimensions(&after.dict), Some((expected, expected / 2)));
        }
    }

    #[test]
    fn jpeg_2000_is_decoded() {
        // 8 x 8 pixels, stored without loss
        let hex = "ff4fff51002f000000000008000000080000000000000000000000080000000800000000000000000003\
            070101070101070101ff52000c00000001000004040001ff5c00044040ff90000a0000000000630001ff\
            93df8080116aa1f0207906f900434f6ddf95f77fdf8078128e2ad0f60adbc0d8deceead57600df816811\
            507239ca3ba2b87a6d56b083ea047278641a04c65046fcb347574c874e4fba4497c8c4f0f87d28fa520b\
            a5afffd9";
        let hex = hex.as_bytes().as_chunks::<2>().0.iter();
        let hex = hex.map(|byte| u8::from_str_radix(str::from_utf8(byte).unwrap(), 16).unwrap());
        let dict = dictionary! { "Width" => 8, "Height" => 8, "Filter" => "JPXDecode" };
        let mut image = Stream::new(dict, hex.collect());
        let pixel = |idx: u8| [idx % 8 * 32, idx / 8 * 32, idx % 8 * (idx / 8) * 4];
        let expected: Vec<u8> = (0..64).flat_map(pixel).collect();
        assert_eq!(decode(&image, 3).unwrap().data, expected);
        assert!(
            decode(&image, 1).is_none(),
            "colors don't match the color space"
        );
        // the size is stored at bytes 8 and 24 (of the only tile), the bits per color at 42
        for (case, bytes, at) in [
            (
                "absurd size",
                &[0x7f, 255, 255, 255, 0x7f, 255, 255, 255][..],
                &[8, 24][..],
            ),
            ("7 bits per color", &[6], &[42, 45, 48]),
        ] {
            let mut damaged = image.clone();
            for &start in at {
                damaged.content[start..start + bytes.len()].copy_from_slice(bytes);
            }
            assert!(decode(&damaged, 3).is_none(), "{case}");
        }
        image.dict.set("Decode", vec![1.into(), 0.into()]);
        assert!(decode(&image, 3).is_none(), "readers disagree on /Decode");
    }

    #[test]
    fn palettes_are_expanded_to_their_base_colors() {
        let indexes = Pixels {
            data: picture(800, 400, 1).data.iter().map(|px| px / 8).collect(),
            ..picture(800, 400, 1)
        };
        let palette: Vec<u8> = (0..32_u8)
            .flat_map(|idx| [idx * 8, 255 - idx * 8, 90])
            .collect();
        let string = |bytes| Object::String(bytes, lopdf::StringFormat::Hexadecimal);
        let space = |bytes| {
            vec![
                "Indexed".into(),
                "DeviceRGB".into(),
                31.into(),
                string(bytes),
            ]
        };
        let content = "144 0 0 72 0 0 cm /A Do";
        let (mut doc, [id]) = page([image(&indexes, space(palette.clone()))], content);
        let after = shrunk(&mut doc, id, ImageMode::Dpi150);
        assert_eq!(
            after.dict.get(b"ColorSpace").unwrap().as_name().unwrap(),
            b"DeviceRGB"
        );
        let color = decode(&after, 3).unwrap().data[..3].to_vec();
        let expected = &palette[usize::from(indexes.data[0]) * 3..][..3];
        assert!(
            color.iter().zip(expected).all(|(a, b)| a.abs_diff(*b) < 12),
            "{color:?} vs {expected:?}"
        );
        // its own base, must not recurse forever
        let mut looped = space(palette.clone());
        looped[1] = id.into();
        doc.set_object(id, looped);
        assert!(colors(&doc, &id.into()).is_none());
        // indexes beyond the palette
        let (mut doc, [id]) = page([image(&indexes, space(palette[..30].to_vec()))], content);
        assert!(!shrunk(&mut doc, id, ImageMode::Dpi150).dict.has(b"Filter"));
    }

    #[test]
    fn images_that_cannot_be_shrunk_safely_are_left_alone() {
        let pixels = picture(800, 400, 3);
        let content = "144 0 0 72 0 0 cm /A Do";
        let with = |key: &str, value: Object| {
            let mut stream = image(&pixels, "DeviceRGB");
            stream.dict.set(key, value);
            stream
        };
        let separation = vec!["Separation".into(), "Gold".into()];
        for (stream, content) in [
            (with("ImageMask", true.into()), content),
            (with("Mask", vec![0.into(); 6].into()), content),
            (with("BitsPerComponent", 4.into()), content),
            (with("ColorSpace", separation.into()), content),
            (with("Height", 401.into()), content), // too little data
            (with("Height", i64::MAX.into()), content),
            (with("Filter", "JPXDecode".into()), content),
            (
                image(&pixels, "DeviceRGB"),
                "144 0 0 72 0 0 cm /A Do BI /W 1 ID x",
            ), // broken content
        ] {
            let (mut doc, [id]) = page([stream.clone()], content);
            assert_eq!(shrunk(&mut doc, id, ImageMode::Dpi150), stream);
        }
    }

    #[test]
    fn images_also_drawn_outside_page_content_are_left_alone() {
        let picture = image(&picture(800, 400, 3), "DeviceRGB");
        let small = "20 0 0 10 0 0 cm /A Do 1 0 0 1 9 9 cm /B Do";
        let unit = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
        let (mut doc, [id, form_id]) = page([picture.clone(), empty()], small);
        doc.set_object(form_id, form("/A Do", id, unit));
        assert_ne!(shrunk(&mut doc.clone(), id, ImageMode::Dpi150), picture);
        let resources = dictionary! { "XObject" => dictionary! { "A" => id } };
        let font = dictionary! { "CharProcs" => dictionary! {}, "Resources" => resources };
        for other_use in [
            // a Type 3 font written directly into another dictionary
            dictionary! { "Font" => dictionary! { "T" => font } },
            dictionary! { "AP" => dictionary! { "N" => form_id } },
            dictionary! { "SMask" => dictionary! { "S" => "Luminosity", "G" => form_id } },
        ] {
            let mut doc = doc.clone();
            doc.add_object(other_use.clone());
            assert_eq!(
                shrunk(&mut doc, id, ImageMode::Dpi150),
                picture,
                "{other_use:?}"
            );
        }
        let (mut doc, [id]) = page([picture.clone()], small.split_at(24).0);
        doc.add_object(form("/A Do", id, unit)); // never drawn by a page, e.g. a pattern
        assert_eq!(shrunk(&mut doc, id, ImageMode::Dpi150), picture);
    }

    #[test]
    fn images_inside_forms_are_sized_by_both_matrices() {
        let (mut doc, [form_id]) = page([empty()], "2 0 0 2 0 0 cm /A Do");
        let id = doc.add_object(image(&picture(800, 400, 3), "DeviceRGB"));
        let half = [0.5, 0.0, 0.0, 0.5, 0.0, 0.0];
        doc.set_object(form_id, form("144 0 0 72 0 0 cm /A Do", id, half));
        let after = shrunk(&mut doc, id, ImageMode::Dpi150);
        assert_eq!(dimensions(&after.dict), Some((300, 150)));
    }

    #[test]
    fn forms_that_draw_themselves_end() {
        let (mut doc, [form_id]) = page([empty()], "/A Do");
        doc.set_object(
            form_id,
            form("/A Do /A Do", form_id, [1.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        );
        assert!(shown_images(&doc).is_none());
    }
}
