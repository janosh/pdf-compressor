//! Stores 8-bit images like PNG does: each value as its difference from a neighboring one, which
//! compresses better.

use std::io::Write;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use lopdf::{Object, Stream, dictionary};

use crate::images::dimensions;

/// Store an 8-bit image that way if it gets smaller. `pixels` is its uncompressed data.
pub fn shrink(image: &mut Stream, pixels: &[u8]) {
    let depth = image.dict.get(b"BitsPerComponent");
    let Some((width, height)) = dimensions(&image.dict) else {
        return;
    };
    let channels = pixels.len() / (width * height);
    let is_complete = pixels.len() == width * height * channels;
    // every predictor is tried on a whole row, so limit the memory it needs
    let is_too_wide = width > usize::from(u16::MAX);
    if !is_complete
        || is_too_wide
        || !(1..=4).contains(&channels)
        || !matches!(depth, Ok(Object::Integer(8)))
    {
        return;
    }
    let mut smaller = Stream::new(image.dict.clone(), pack(pixels, width * channels, channels));
    let parms = dictionary! {
        "Predictor" => 15, "Colors" => channels as i64, "Columns" => width as i64,
    };
    smaller.dict.set("Filter", "FlateDecode");
    smaller.dict.set("DecodeParms", parms);
    // the settings take about 50 bytes, too much for some of the smallest images
    if smaller.content.len() + 50 < image.content.len() {
        *image = smaller;
    }
}

/// PNG's predictor 4: the left, upper or upper left neighbor, whichever is closest to
/// left + above - corner.
fn closest_neighbor(left: u8, above: u8, corner: u8) -> u8 {
    let target = i16::from(left) + i16::from(above) - i16::from(corner);
    let distance = |value: &u8| target.abs_diff(i16::from(*value));
    let [mut closest, others @ ..] = [left, above, corner];
    for other in others {
        if distance(&other) < distance(&closest) {
            closest = other;
        }
    }
    closest
}

/// Compress rows of pixels. PDF readers can undo it if told that PNG predictors were used.
fn pack(pixels: &[u8], row_len: usize, channels: usize) -> Vec<u8> {
    // compressed row by row, since large images take a lot of memory
    let mut out = ZlibEncoder::new(Vec::new(), Compression::best());
    let blank = vec![0; row_len];
    let mut above = &blank[..];
    // PNG's predictor 3, the mean of left and above, would make most images larger
    let mut candidates = [0, 1, 2, 4].map(|predictor| vec![predictor; 1 + row_len]);
    for row in pixels.chunks_exact(row_len) {
        let [plain, by_left, by_above, by_closest] = &mut candidates;
        plain[1..].copy_from_slice(row);
        for (x, &value) in row.iter().enumerate() {
            let [left, corner] = match x.checked_sub(channels) {
                Some(before) => [row[before], above[before]],
                None => [0, 0],
            };
            by_left[x + 1] = value.wrapping_sub(left);
            by_above[x + 1] = value.wrapping_sub(above[x]);
            by_closest[x + 1] = value.wrapping_sub(closest_neighbor(left, above[x], corner));
        }
        // small differences in either direction compress best
        let cost = |row: &&Vec<u8>| -> u64 {
            let sizes = row[1..]
                .iter()
                .map(|&value| value.cast_signed().unsigned_abs());
            sizes.map(u64::from).sum()
        };
        let best = candidates.iter().min_by_key(cost).expect("there are four");
        out.write_all(best).expect("writing to a Vec can't fail");
        above = row;
    }
    out.finish().expect("writing to a Vec can't fail")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf::{deflate, inflate, unpack};

    #[test]
    fn every_predictor_can_be_undone() {
        let (width, channels) = (50, 3);
        let value = |idx: usize| {
            let (x, y) = (idx % (width * channels), idx / (width * channels));
            let noise = (idx * idx / 7 * 31) as u8;
            match y % 5 {
                0 => noise % 9,                // small values
                1 => (x / channels * 9) as u8, // like the pixel to the left
                2 => noise,
                3 => ((idx - width * channels).pow(2) / 7 * 31) as u8, // like the one above
                _ => ((idx - 2 * width * channels).pow(2) / 7 * 31) as u8, // again
            }
        };
        let pixels: Vec<_> = (0..width * channels * 40).map(value).collect();
        let packed = pack(&pixels, width * channels, channels);
        let rows = inflate(&packed).unwrap();
        let rows = rows.chunks_exact(1 + width * channels);
        let used: std::collections::BTreeSet<_> = rows.map(|row| row[0]).collect();
        assert!(used.is_superset(&[0, 1, 2].into()), "only {used:?}");
        let parms = dictionary! { "Predictor" => 15, "Colors" => 3, "Columns" => width as i64 };
        let dict = dictionary! { "Filter" => "FlateDecode", "DecodeParms" => parms };
        assert_eq!(unpack(&Stream::new(dict, packed)).unwrap(), pixels);
    }

    #[test]
    fn images_shrink_and_keep_every_value() {
        let (width, height) = (40, 30);
        for channels in [1, 3, 4] {
            // a slope in both directions, only predictable from three neighbors
            let pixel = |idx: usize| {
                let (x, y, channel) = (
                    idx / channels % width,
                    idx / channels / width,
                    idx % channels,
                );
                (x * x + y * y * 3 + channel * 50) as u8
            };
            let pixels: Vec<_> = (0..width * height * channels).map(pixel).collect();
            let image = |depth: i64, pixels: &[u8]| {
                let dict = dictionary! {
                    "Width" => width as i64, "Height" => height as i64,
                    "BitsPerComponent" => depth, "Filter" => "FlateDecode",
                };
                Stream::new(dict, deflate(pixels))
            };
            let plain = image(8, &pixels);
            let mut shrunk = plain.clone();
            shrink(&mut shrunk, &pixels);
            let sizes = [&plain, &shrunk].map(|image| image.content.len());
            assert!(sizes[1] * 2 < sizes[0], "{channels} channels: {sizes:?}");
            assert_eq!(unpack(&shrunk).unwrap(), pixels);

            // other depths and data that isn't as long as the image says
            for (depth, pixels) in [(16, &pixels[..]), (8, &pixels[1..]), (8, &pixels[..9])] {
                let plain = image(depth, pixels);
                let mut kept = plain.clone();
                shrink(&mut kept, pixels);
                assert_eq!(kept, plain);
            }

            // one wide row with the same content
            for (width, is_predicted) in [(60_000, true), (70_000, false)] {
                let row = pixels.iter().copied().cycle().take(width * channels);
                let row: Vec<_> = row
                    .enumerate()
                    .map(|(x, value)| value ^ (x / 999) as u8)
                    .collect();
                let mut wide = image(8, &row);
                wide.dict.set("Width", width as i64);
                wide.dict.set("Height", 1);
                shrink(&mut wide, &row);
                assert_eq!(wide.dict.has(b"DecodeParms"), is_predicted, "{width}");
            }
        }
    }
}
