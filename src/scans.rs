//! Lossless recompression of black-and-white images, mostly faxes and scans, as JBIG2. Only its
//! generic coding is used, which stores every pixel. Its symbol coding saves more by reusing
//! similar letters, which is how scanners have swapped digits.

use hayro_ccitt::EncodingMode;
use hayro_jbig2::Page;
use lopdf::{Dictionary, Document, Object, Stream};
use rayon::prelude::*;

use crate::images::{Colors, colors, dimensions, resolve};
use crate::pdf::unpack;

/// One byte per pixel, 1 where JBIG2 stores a set bit, i.e. where the PDF's own value is 0.
#[derive(Clone, Debug, PartialEq)]
struct Bitmap {
    width: usize,
    pixels: Vec<u8>,
}

/// Replace black-and-white images that are smaller as JBIG2.
pub fn shrink(doc: &mut Document) {
    let images: Vec<_> = doc.objects.iter().collect();
    let replaced: Vec<_> = images
        .into_par_iter()
        .filter_map(|(&id, object)| {
            let image = object.as_stream().ok()?;
            let bitmap = decode(doc, image)?;
            let data = encode(&bitmap);
            // the encoder is checked against an independent decoder every time
            let is_same = decode_jbig2(&data, bitmap.width)? == bitmap;
            (is_same && data.len() < image.content.len()).then_some((id, data))
        })
        .collect();
    for (id, data) in replaced {
        if let Some(Object::Stream(image)) = doc.objects.get_mut(&id) {
            image.dict.remove(b"DecodeParms");
            image.dict.set("Filter", "JBIG2Decode");
            image.set_content(data);
        }
    }
}

fn decode(doc: &Document, image: &Stream) -> Option<Bitmap> {
    let dict = &image.dict;
    if !matches!(dict.get(b"Subtype").and_then(Object::as_name), Ok(b"Image")) {
        return None;
    }
    // blank pages take a few bytes at any size, so limit the memory they need
    let (width, height) = dimensions(dict).filter(|(width, height)| {
        width
            .checked_mul(*height)
            .is_some_and(|size| size <= 150_000_000)
    })?;
    let first = |key| match resolve(doc, dict.get(key).ok())? {
        Object::Array(items) if items.len() == 1 => resolve(doc, items.first()),
        Object::Array(_) => None,
        object => Some(object),
    };
    let parms = first(b"DecodeParms".as_slice()).and_then(|parms| parms.as_dict().ok());
    let filter = first(b"Filter").and_then(|filter| filter.as_name().ok());
    let bitmap = if filter == Some(b"CCITTFaxDecode") {
        decode_ccitt(doc, image, parms, width, height)?
    } else {
        let is_mask = matches!(dict.get(b"ImageMask"), Ok(Object::Boolean(true)));
        let depth = dict.get(b"BitsPerComponent").and_then(Object::as_i64);
        let is_jbig2 = filter == Some(b"JBIG2Decode"); // hardly gets smaller
        if is_jbig2 || depth.unwrap_or(if is_mask { 1 } else { 8 }) != 1 {
            return None;
        }
        let has_one_channel = is_mask
            || matches!(
                colors(doc, dict.get(b"ColorSpace").ok()?)?,
                Colors::Direct(1) | Colors::Palette(..)
            );
        if !has_one_channel {
            return None;
        }
        let data = unpack(image)?;
        let row_len = width.div_ceil(8);
        if data.len() < row_len * height {
            return None;
        }
        let bit = |row: &[u8], x: usize| 1 - (row[x / 8] >> (7 - x % 8) & 1);
        let rows = data.chunks_exact(row_len).take(height);
        let pixels = rows.flat_map(|row| (0..width).map(move |x| bit(row, x)));
        Bitmap {
            width,
            pixels: pixels.collect(),
        }
    };
    (bitmap.pixels.len() == width * height).then_some(bitmap)
}

fn decode_ccitt(
    doc: &Document,
    image: &Stream,
    parms: Option<&Dictionary>,
    width: usize,
    height: usize,
) -> Option<Bitmap> {
    struct Rows {
        bitmap: Bitmap,
        black: u8,
    }
    impl hayro_ccitt::Decoder for Rows {
        fn push_row(&mut self, changes: &[u32]) {
            let start = self.bitmap.pixels.len();
            let mut color = 1 - self.black;
            let ends = changes.iter().map(|&x| x as usize);
            for end in ends.chain([self.bitmap.width]) {
                self.bitmap
                    .pixels
                    .resize(start + end.min(self.bitmap.width), color);
                color = 1 - color;
            }
        }
    }
    let setting = |key: &str| resolve(doc, parms.and_then(|parms| parms.get(key.as_bytes()).ok()));
    let number = |key, default| setting(key).map_or(Some(default), |value| value.as_i64().ok());
    let flag = |key, default| setting(key).map_or(Some(default), |value| value.as_bool().ok());
    if number("Columns", 1728)? != width as i64 {
        return None;
    }
    let settings = hayro_ccitt::DecodeSettings {
        columns: width as u32,
        rows: height as u32,
        end_of_block: flag("EndOfBlock", true)?,
        end_of_line: flag("EndOfLine", false)?,
        rows_are_byte_aligned: flag("EncodedByteAlign", false)?,
        encoding: match number("K", 0)? {
            ..0 => EncodingMode::Group4,
            0 => EncodingMode::Group3_1D,
            1.. => EncodingMode::Group3_2D,
        },
        strict: true,
        cancel: None,
    };
    let bitmap = Bitmap {
        width,
        pixels: Vec::with_capacity(width * height),
    };
    let black = u8::from(!flag("BlackIs1", false)?);
    let mut rows = Rows { bitmap, black };
    hayro_ccitt::decode(&image.content, &mut rows, &settings).ok()?;
    Some(rows.bitmap)
}

fn decode_jbig2(data: &[u8], width: usize) -> Option<Bitmap> {
    let settings = hayro_jbig2::DecodeSettings {
        strict: true,
        ..Default::default()
    };
    let page = Page::new_embedded(data, None, &settings)
        .ok()?
        .decode()
        .ok()?;
    let pixel = |row: &[u32], x: usize| (row[x / 32] >> (31 - x % 32) & 1) as u8;
    let pixels = page
        .rows()
        .flat_map(|row| (0..width).map(move |x| pixel(row, x)));
    (page.width() as usize == width).then(|| Bitmap {
        width,
        pixels: pixels.collect(),
    })
}

// === JBIG2 encoder (ITU-T T.88) ===

const PAGE: u8 = 48;
const LOSSLESS_REGION: u8 = 39;

fn encode(bitmap: &Bitmap) -> Vec<u8> {
    let width = bitmap.width as u32;
    let height = (bitmap.pixels.len() / bitmap.width) as u32;
    let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
    let mut out = Vec::new();
    let mut segment = |kind: u8, data: &[&[u8]]| {
        let data = data.concat();
        out.extend([0, 0, 0, u8::from(kind != PAGE), kind, 0, 1]);
        out.extend((data.len() as u32).to_be_bytes());
        out.extend(data);
    };
    // unknown resolution, lossless, no stripes
    segment(PAGE, &[&size, &[0; 8], &[1, 0, 0]]);
    // at the origin, predict repeated rows, adaptive pixels at their usual places
    let position = [0, 0, 0, 0, 0, 0, 0, 0, 0];
    let settings = [0b1000, 3, 0xff, 0xfd, 0xff, 2, 0xfe, 0xfe, 0xfe];
    segment(
        LOSSLESS_REGION,
        &[&size, &position, &settings, &encode_pixels(bitmap)],
    );
    out
}

fn encode_pixels(bitmap: &Bitmap) -> Vec<u8> {
    let blank = vec![0; bitmap.width];
    let (mut above, mut above_2) = (&blank[..], &blank[..]);
    let mut coder = ArithmeticCoder::new();
    let mut was_repeated = false;
    for row in bitmap.pixels.chunks_exact(bitmap.width) {
        let is_repeated = row == above;
        coder.push(0x9b25, u8::from(is_repeated != was_repeated));
        was_repeated = is_repeated;
        if !is_repeated {
            let at = |row: &[u8], x: usize| usize::from(row.get(x).copied().unwrap_or(0));
            // the 16 pixels before this one: 4 to its left, 7 above and 5 above those
            let mut left = 0;
            let mut near = at(above, 0) << 2 | at(above, 1) << 1 | at(above, 2);
            let mut far = at(above_2, 0) << 1 | at(above_2, 1);
            for (x, &pixel) in row.iter().enumerate() {
                near = (near << 1 | at(above, x + 3)) & 0x7f;
                far = (far << 1 | at(above_2, x + 2)) & 0x1f;
                coder.push(far << 11 | near << 4 | left, pixel);
                left = (left << 1 | usize::from(pixel)) & 0xf;
            }
        }
        (above_2, above) = (above, row);
    }
    coder.finish()
}

/// Probability estimates: size of the less likely part, next state after the more and the
/// less likely pixel, whether the latter also swaps which one is more likely (table E.1).
#[rustfmt::skip]
const STATES: [(u32, u8, u8, bool); 47] = [
    (0x5601, 1, 1, true), (0x3401, 2, 6, false), (0x1801, 3, 9, false), (0x0ac1, 4, 12, false),
    (0x0521, 5, 29, false), (0x0221, 38, 33, false), (0x5601, 7, 6, true), (0x5401, 8, 14, false),
    (0x4801, 9, 14, false), (0x3801, 10, 14, false), (0x3001, 11, 17, false), (0x2401, 12, 18, false),
    (0x1c01, 13, 20, false), (0x1601, 29, 21, false), (0x5601, 15, 14, true), (0x5401, 16, 14, false),
    (0x5101, 17, 15, false), (0x4801, 18, 16, false), (0x3801, 19, 17, false), (0x3401, 20, 18, false),
    (0x3001, 21, 19, false), (0x2801, 22, 19, false), (0x2401, 23, 20, false), (0x2201, 24, 21, false),
    (0x1c01, 25, 22, false), (0x1801, 26, 23, false), (0x1601, 27, 24, false), (0x1401, 28, 25, false),
    (0x1201, 29, 26, false), (0x1101, 30, 27, false), (0x0ac1, 31, 28, false), (0x09c1, 32, 29, false),
    (0x08a1, 33, 30, false), (0x0521, 34, 31, false), (0x0441, 35, 32, false), (0x02a1, 36, 33, false),
    (0x0221, 37, 34, false), (0x0141, 38, 35, false), (0x0111, 39, 36, false), (0x0085, 40, 37, false),
    (0x0049, 41, 38, false), (0x0025, 42, 39, false), (0x0015, 43, 40, false), (0x0009, 44, 41, false),
    (0x0005, 45, 42, false), (0x0001, 45, 43, false), (0x5601, 46, 46, false),
];

/// The MQ coder of annex E, with its registers A, C and CT.
struct ArithmeticCoder {
    interval: u32,
    code: u32,
    free_bits: u32,
    /// Starts with a placeholder byte that a carry could go into.
    out: Vec<u8>,
    /// State and more likely pixel for each combination of neighbors.
    contexts: Vec<(u8, u8)>,
}

impl ArithmeticCoder {
    fn new() -> Self {
        let (out, contexts) = (vec![0], vec![(0, 0); 1 << 16]);
        Self {
            interval: 0x8000,
            code: 0,
            free_bits: 12,
            out,
            contexts,
        }
    }

    fn push(&mut self, context: usize, pixel: u8) {
        let (state, likely) = &mut self.contexts[context];
        let (unlikely_part, after_likely, after_unlikely, swaps) = STATES[usize::from(*state)];
        self.interval -= unlikely_part;
        let is_likely = pixel == *likely;
        // the larger part goes to the more likely pixel
        if is_likely == (self.interval < unlikely_part) {
            self.interval = unlikely_part;
        } else {
            self.code += unlikely_part;
        }
        if is_likely && self.interval & 0x8000 != 0 {
            return;
        }
        *state = if is_likely {
            after_likely
        } else {
            after_unlikely
        };
        *likely ^= u8::from(!is_likely && swaps);
        while self.interval & 0x8000 == 0 {
            self.interval <<= 1;
            self.code <<= 1;
            self.free_bits -= 1;
            if self.free_bits == 0 {
                self.write_byte();
            }
        }
    }

    fn write_byte(&mut self) {
        let last = self.out.last_mut().expect("starts with a placeholder");
        if *last != 0xff && self.code >= 0x800_0000 {
            *last += 1; // carry
            self.code &= 0x7ff_ffff;
        }
        // a byte after 0xff only holds 7 bits, to leave room for a carry
        let shift = if *last == 0xff { 20 } else { 19 };
        self.out.push((self.code >> shift) as u8);
        self.code &= (1 << shift) - 1;
        self.free_bits = 27 - shift;
    }

    fn finish(mut self) -> Vec<u8> {
        let end = self.code + self.interval;
        self.code |= 0xffff;
        if self.code >= end {
            self.code -= 0x8000;
        }
        for _ in 0..2 {
            self.code <<= self.free_bits;
            self.write_byte();
        }
        if self.out.last() != Some(&0xff) {
            self.out.push(0xff);
        }
        self.out.push(0xac);
        self.out.remove(0);
        self.out
    }
}

#[cfg(test)]
mod tests {
    use lopdf::dictionary;

    use super::*;

    fn image(dict: Dictionary, content: Vec<u8>) -> Stream {
        let mut dict = dict;
        dict.set("Subtype", "Image");
        Stream::new(dict, content)
    }

    #[test]
    fn encoding_keeps_every_pixel() {
        let mut noise = 1_u32;
        let mut random = || {
            noise = noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
            noise >> 16
        };
        for (width, height) in [(1, 1), (2, 3), (8, 2), (33, 40), (333, 200)] {
            // from blank through sparse and even to all black
            for share in [0, 1, 50, 99, 100] {
                let mut pixels = vec![0; width * height];
                pixels.fill_with(|| u8::from(random() % 100 < share));
                pixels[width * height / 2..].sort_unstable(); // smooth areas and repeated rows
                let bitmap = Bitmap { width, pixels };
                let decoded = decode_jbig2(&encode(&bitmap), width);
                assert!(
                    decoded == Some(bitmap),
                    "{width} x {height}, {share}% black"
                );
            }
        }
    }

    #[test]
    fn faxes_are_decoded_as_their_settings_say() {
        // 16 pixels wide: two black rows and a white one, then the end-of-block marker
        let bits = "001 00110101 0000010111  1 1  0001  000000000001 000000000001".replace(' ', "");
        let bytes = bits.as_bytes().chunks(8);
        let bytes: Vec<u8> = bytes
            .map(|bits| {
                let bits = str::from_utf8(bits).unwrap();
                u8::from_str_radix(&format!("{bits:0<8}"), 2).unwrap()
            })
            .collect();
        let decoded = |parms: Dictionary, height: i64, bytes: &[u8]| {
            let dict = dictionary! {
                "Width" => 16, "Height" => height, "Filter" => "CCITTFaxDecode",
                "DecodeParms" => vec![parms.into()],
            };
            let bitmap = decode(&Document::new(), &image(dict, bytes.to_vec()))?;
            Some(
                bitmap
                    .pixels
                    .chunks(16)
                    .map(|row| (row[0], row[15]))
                    .collect::<Vec<_>>(),
            )
        };
        let parms = |k: i64, columns: i64, black_is_1: bool| {
            dictionary! { "K" => k, "Columns" => columns, "BlackIs1" => black_is_1 }
        };
        let rows = vec![(1, 1), (1, 1), (0, 0)];
        assert_eq!(decoded(parms(-1, 16, false), 3, &bytes), Some(rows));
        let rows = vec![(0, 0), (0, 0), (1, 1)];
        assert_eq!(decoded(parms(-1, 16, true), 3, &bytes), Some(rows));
        assert_eq!(
            decoded(parms(-1, 15, false), 3, &bytes),
            None,
            "other width"
        );
        assert_eq!(
            decoded(parms(-1, 16, false), 4, &bytes),
            None,
            "missing row"
        );
        assert_eq!(
            decoded(parms(-1, 16, false), 3, &bytes[..2]),
            None,
            "cut off"
        );
        let mut damaged = bytes.clone();
        damaged[0] ^= 0b0100_0000; // lenient decoders make this a blank page
        assert_eq!(decoded(parms(-1, 16, false), 3, &damaged), None, "damaged");
    }

    #[test]
    fn only_black_and_white_images_are_replaced() {
        let rows: Vec<u8> = (0..200 * 25)
            .map(|idx| (idx / 25 * 7 % 256) as u8)
            .collect();
        let palette = Object::string_literal([0, 0, 0, 9, 9, 9]);
        let palette = vec!["Indexed".into(), "DeviceRGB".into(), 1.into(), palette];
        let (gray, rgb) = (Object::from("DeviceGray"), Object::from("DeviceRGB"));
        for (space, depth, is_mask, is_replaced) in [
            (Some(gray.clone()), 1, false, true),
            (Some(palette.into()), 1, false, true),
            (None, 1, true, true),
            (Some(rgb), 1, false, false),
            (Some(gray), 8, false, false),
        ] {
            let mut dict = dictionary! {
                "Width" => 200, "Height" => 200, "BitsPerComponent" => depth,
                "ImageMask" => is_mask, "Decode" => vec![1.into(), 0.into()],
            };
            if let Some(space) = space {
                dict.set("ColorSpace", space);
            }
            let mut doc = Document::new();
            let before = image(dict, rows.clone());
            let id = doc.add_object(before.clone());
            shrink(&mut doc);
            let after = doc.get_object(id).unwrap().as_stream().unwrap();
            assert_eq!(*after != before, is_replaced, "{before:?}");
            if is_replaced {
                assert!(after.content.len() * 2 < rows.len());
                assert_eq!(
                    after.dict.get(b"Decode").unwrap(),
                    before.dict.get(b"Decode").unwrap()
                );
                let pixels = decode_jbig2(&after.content, 200);
                assert_eq!(pixels, decode(&doc, &before));
            }
        }
    }
}
