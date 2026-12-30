//! Shrinks PDFs without changing how they look: repacks compressed data, merges duplicate
//! streams, drops unreachable objects and stores the rest in object streams. Image
//! recompression, the only lossy step, is opt-in and lives in `images`.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use lopdf::{Document, LoadOptions, Object, ObjectId, SaveOptions, Stream};
use rayon::prelude::*;

use crate::Result;
use crate::images::{self, ImageMode, Skipped};
use crate::{jpeg, png, scans};

#[derive(Clone, Copy)]
pub struct Options<'a> {
    pub images: ImageMode,
    /// Remove the accessibility structure screen readers use.
    pub strip_tags: bool,
    pub password: Option<&'a str>,
}

/// What compressing a PDF changed.
pub struct Report {
    /// How images were treated.
    pub images: ImageMode,
    pub before: Usage,
    pub after: Usage,
    pub skipped: Skipped,
}

/// Bytes taken up by the main parts of a PDF.
#[derive(Default)]
pub struct Usage {
    pub images: u64,
    pub fonts: u64,
    /// What pages draw: text, lines and shapes.
    pub graphics: u64,
}

/// Compress a PDF held in memory into the returned bytes. The result may be larger, the caller compares sizes.
pub fn compress(pdf: &[u8], options: &Options) -> Result<(Vec<u8>, Report)> {
    // Lenient parsing skips objects it can't read, which would silently lose content
    let load = LoadOptions {
        password: options.password.map(str::to_owned),
        strict: true,
        ..Default::default()
    };
    let mut doc = Document::load_mem_with_options(pdf, load)
        .map_err(|err| format!("can't read PDF: {err}"))?;
    if doc.is_encrypted() || (doc.was_encrypted() && options.password.is_none()) {
        return Err(
            "encrypted, pass --password (\"\" if it opens without one) to save an unprotected copy"
                .to_owned(),
        );
    }
    if doc.get_pages().is_empty() {
        return Err("no pages found".to_owned());
    }
    if doc.objects.values().any(is_signature) {
        return Err("digitally signed, compressing it would invalidate the signature".to_owned());
    }

    let before = usage(&doc);
    if options.strip_tags {
        strip_tags(&mut doc);
    }
    doc.prune_objects();
    doc.objects.par_iter_mut().for_each(|(_, object)| {
        if let Object::Stream(stream) = object {
            repack(stream);
        }
    });
    // these have to beat repacked data
    let skipped = images::shrink(&mut doc, options.images);
    scans::shrink(&mut doc);
    merge_duplicate_streams(&mut doc);
    doc.prune_objects(); // e.g. palettes of images that are now JPEGs
    let after = usage(&doc);
    // stray entries would mix with those of the object table, which shares its dictionary
    doc.trailer.remove(b"Length");
    doc.trailer.remove(b"DecodeParms");

    let mut bytes = Vec::new();
    let save = SaveOptions::builder()
        .use_object_streams(true)
        .use_xref_streams(true)
        .max_objects_per_stream(200)
        .compression_level(9)
        .build();
    doc.save_with_options(&mut bytes, save)
        .map_err(|err| format!("can't write PDF: {err}"))?;
    deflate_object_table(&mut bytes);
    let report = Report {
        images: options.images,
        before,
        after,
        skipped,
    };
    Ok((bytes, report))
}

fn usage(doc: &Document) -> Usage {
    let contents = doc.page_iter().flat_map(|page| doc.get_page_contents(page));
    let contents: HashSet<_> = contents.collect();
    let dicts = doc
        .objects
        .values()
        .filter_map(|object| object.as_dict().ok());
    let fonts: HashSet<_> = dicts
        .flat_map(|dict| [&b"FontFile"[..], b"FontFile2", b"FontFile3"].map(|key| dict.get(key)))
        .filter_map(|file| file.and_then(Object::as_reference).ok())
        .collect();
    let mut usage = Usage::default();
    for (id, object) in &doc.objects {
        let Object::Stream(stream) = object else {
            continue;
        };
        let part = match stream.dict.get(b"Subtype").and_then(Object::as_name) {
            Ok(b"Image") => &mut usage.images,
            Ok(b"Form") => &mut usage.graphics,
            _ if fonts.contains(id) => &mut usage.fonts,
            _ if contents.contains(id) => &mut usage.graphics,
            _ => continue,
        };
        *part += stream.content.len() as u64;
    }
    usage
}

// lopdf ends each file with an uncompressed table of 7 bytes per object, saying where it is.
fn deflate_object_table(pdf: &mut Vec<u8>) {
    let last = |text: &[u8]| {
        let position = pdf.windows(text.len()).rposition(|part| part == text);
        position.expect("lopdf writes an object table")
    };
    let (length, start, end) = (last(b"/Length "), last(b">>stream\n"), last(b"\nendstream"));
    // neighboring rows are similar, so store differences (PNG's "up" predictor)
    let (mut rows, mut above) = (Vec::new(), &[0; 7]);
    for row in pdf[start + b">>stream\n".len()..end].as_chunks::<7>().0 {
        rows.push(2);
        rows.extend(
            row.iter()
                .zip(above)
                .map(|(new, old)| new.wrapping_sub(*old)),
        );
        above = row;
    }
    let packed = deflate(&rows);
    let mut table = format!(
        "/Length {}/Filter/FlateDecode/DecodeParms<</Predictor 12/Columns 7>>>>stream\n",
        packed.len()
    )
    .into_bytes();
    table.extend(packed);
    pdf.splice(length..end, table);
}

// Every signature dictionary lists the bytes it covers in /ByteRange.
fn is_signature(object: &Object) -> bool {
    match object {
        Object::Dictionary(dict) => {
            dict.has(b"ByteRange") || dict.iter().any(|(_, value)| is_signature(value))
        }
        Object::Array(items) => items.iter().any(is_signature),
        _ => false,
    }
}

fn strip_tags(doc: &mut Document) {
    if let Ok(catalog) = doc.catalog_mut() {
        catalog.remove(b"StructTreeRoot");
        catalog.remove(b"MarkInfo");
    }
    for object in doc.objects.values_mut() {
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => continue,
        };
        dict.remove(b"StructParent");
        dict.remove(b"StructParents");
    }
}

/// Streams that unpack to more bytes stay as they are, a few kB can be made to fill all memory.
const MAX_SIZE: usize = 1 << 30;

pub fn deflate(data: &[u8]) -> Vec<u8> {
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::best());
    encoder
        .write_all(data)
        .expect("writing to a Vec can't fail");
    encoder.finish().expect("writing to a Vec can't fail")
}

/// A stream's data without its compression. None if that can't be undone reliably, e.g. lopdf
/// ignores filters and parameters stored as separate objects.
pub fn unpack(stream: &Stream) -> Option<Vec<u8>> {
    fn has_reference(object: &Object) -> bool {
        match object {
            Object::Reference(_) => true,
            Object::Array(items) => items.iter().any(has_reference),
            Object::Dictionary(dict) => dict.iter().any(|(_, value)| has_reference(value)),
            _ => false,
        }
    }
    let settings = [b"Filter".as_slice(), b"DecodeParms"].map(|key| stream.dict.get(key));
    // lopdf ignores predictors in Brotli data
    let filters = stream.filters().unwrap_or_default();
    let is_misread = filters.contains(&&b"BrotliDecode"[..]) && stream.dict.has(b"DecodeParms");
    if is_misread || settings.into_iter().flatten().any(has_reference) {
        return None;
    }
    stream.get_plain_content_with_limit(MAX_SIZE).ok()
}

pub fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    let mut inflated = Vec::new();
    let mut decoder = ZlibDecoder::new(data).take(MAX_SIZE as u64 + 1);
    let size = decoder.read_to_end(&mut inflated).ok()?;
    (size <= MAX_SIZE).then_some(inflated)
}

// Recompress a stream's data if that makes it smaller. Damaged data is left as it is.
fn repack(stream: &mut Stream) {
    // XMP metadata stays readable for tools that scan files for it
    if stream.dict.has_type(b"Metadata") {
        return;
    }
    let has_settings = stream.dict.has(b"DecodeParms");
    let filters = stream.filters().unwrap_or_default();
    let has_filter = stream.dict.has(b"Filter");
    let data = match filters[..] {
        [] if !has_filter => Some(stream.content.clone()),
        [b"FlateDecode" | b"Fl"] => inflate(&stream.content),
        [b"DCTDecode"] => {
            if let Some(jpeg) = jpeg::repack(&stream.content) {
                stream.set_content(jpeg);
            }
            return;
        }
        [b"FlateDecode", b"DCTDecode"] if !has_settings => {
            if let Some(jpeg) = inflate(&stream.content) {
                let jpeg = jpeg::repack(&jpeg).unwrap_or(jpeg);
                if jpeg.len() < stream.content.len() {
                    stream.dict.set("Filter", "DCTDecode");
                    stream.set_content(jpeg);
                }
            }
            return;
        }
        _ => None,
    };
    let Some(data) = data else { return };
    // Any predictor in /DecodeParms stays, its rows compress better than plain ones
    let packed = deflate(&data);
    if packed.len() < stream.content.len() {
        if !has_filter {
            stream.dict.remove(b"DecodeParms");
            stream.dict.set("Filter", "FlateDecode");
        }
        stream.set_content(packed);
    }
    if !has_filter || !has_settings {
        png::shrink(stream, &data);
    }
}

// Point all references to identical streams (repeated logos, fonts) at the first copy.
fn merge_duplicate_streams(doc: &mut Document) {
    // merging soft masks can make the images that use them identical, hence the loop
    loop {
        let mut firsts: HashMap<&[u8], Vec<(ObjectId, &Stream)>> = HashMap::new();
        let mut same_as: HashMap<ObjectId, ObjectId> = HashMap::new();
        for (&id, object) in &doc.objects {
            let Object::Stream(stream) = object else {
                continue;
            };
            let candidates = firsts.entry(&stream.content).or_default();
            match candidates
                .iter()
                .find(|(_, first)| first.dict == stream.dict)
            {
                Some(&(first, _)) => {
                    same_as.insert(id, first);
                }
                None => candidates.push((id, stream)),
            }
        }
        if same_as.is_empty() {
            return;
        }
        doc.traverse_objects(|object| {
            if let Object::Reference(id) = object
                && let Some(&first) = same_as.get(id)
            {
                *id = first;
            }
        });
        doc.objects.retain(|id, _| !same_as.contains_key(id));
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use clap::ValueEnum;
    use lopdf::xref::XrefType;
    use lopdf::{Dictionary, dictionary};

    use super::*;

    const LOSSLESS: Options = Options {
        images: ImageMode::Keep,
        strip_tags: false,
        password: None,
    };

    // Lenient loading would repair damage done by compressing.
    fn load(pdf: &[u8]) -> lopdf::Result<Document> {
        let strict = LoadOptions {
            strict: true,
            ..Default::default()
        };
        Document::load_mem_with_options(pdf, strict)
    }

    // One page showing two copies of the same logo, tagged for screen readers.
    fn tagged_pdf() -> Vec<u8> {
        let mut doc = Document::with_version("1.4");
        let logo = || {
            let dict = dictionary! {
                "Subtype" => "Image", "Width" => 64, "Height" => 64,
                "ColorSpace" => "DeviceGray", "BitsPerComponent" => 8,
            };
            Stream::new(
                dict,
                (0..4096_u32).map(|px| (px * px % 251) as u8).collect(),
            )
        };
        let (first, second) = (doc.add_object(logo()), doc.add_object(logo()));
        let content = b"/A Do /B Do ".repeat(50);
        let content = doc.add_object(Stream::new(dictionary! {}, content));
        doc.add_object(Stream::new(dictionary! {}, b"unreachable".to_vec()));
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content, "StructParents" => 0,
            "MediaBox" => vec![0.into(), 0.into(), 72.into(), 72.into()],
            "Resources" => dictionary! { "XObject" => dictionary! { "A" => first, "B" => second } },
        });
        let kids = vec![page.into()];
        doc.set_object(
            pages,
            dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => kids },
        );
        let tags = doc.add_object(dictionary! { "Type" => "StructTreeRoot" });
        let catalog = dictionary! {
            "Type" => "Catalog", "Pages" => pages, "StructTreeRoot" => tags,
            "MarkInfo" => dictionary! { "Marked" => true },
        };
        let catalog = doc.add_object(catalog);
        doc.trailer.set("Root", catalog);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        pdf
    }

    #[test]
    fn lossless_mode_keeps_pixels_and_drops_duplicates() {
        let pdf = tagged_pdf();
        let small = compress(&pdf, &LOSSLESS).unwrap().0;
        assert!(
            small.len() < pdf.len() / 2,
            "{} -> {}",
            pdf.len(),
            small.len()
        );
        let (before, after) = [&pdf, &small].map(|pdf| load(pdf).unwrap()).into();
        let images = |doc: &Document| -> Vec<Vec<u8>> {
            let images = doc
                .objects
                .values()
                .filter_map(|object| object.as_stream().ok());
            let images = images.filter(|stream| stream.dict.has(b"Width"));
            images
                .map(|image| image.get_plain_content().unwrap())
                .collect()
        };
        assert_eq!(images(&before).len(), 2);
        assert_eq!(
            images(&after),
            images(&before)[..1],
            "same pixels, stored once"
        );
        let content = |doc: &Document| doc.get_page_content(doc.get_pages()[&1]);
        assert_eq!(content(&after), content(&before));
        assert!(!after.objects.values().any(|object| {
            object
                .as_stream()
                .is_ok_and(|stream| stream.content == b"unreachable")
        }));
    }

    #[test]
    fn tags_are_only_stripped_on_request() {
        for strip_tags in [false, true] {
            let small = compress(
                &tagged_pdf(),
                &Options {
                    strip_tags,
                    ..LOSSLESS
                },
            )
            .unwrap();
            let doc = load(&small.0).unwrap();
            let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
            assert_eq!(page.has(b"StructParents"), !strip_tags);
            for key in ["StructTreeRoot", "MarkInfo"] {
                assert_eq!(
                    doc.catalog().unwrap().has(key.as_bytes()),
                    !strip_tags,
                    "{key}"
                );
            }
        }
    }

    #[test]
    fn streams_are_only_repacked_if_their_encoding_is_understood() {
        let data = b"0 0 1 rg 10 10 150 150 re f\n".repeat(200);
        let mut cut_off = deflate(&data);
        cut_off.truncate(cut_off.len() - 6);
        let stored = {
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::none());
            encoder.write_all(&data).unwrap();
            encoder.finish().unwrap()
        };
        let predictor = dictionary! { "Predictor" => 12, "Columns" => 27 };
        for (dict, content, is_repacked) in [
            (dictionary! {}, &data, true),
            (dictionary! { "Filter" => "FlateDecode" }, &stored, true),
            (
                dictionary! { "Filter" => "FlateDecode", "DecodeParms" => predictor },
                &stored,
                true,
            ),
            (
                dictionary! { "Filter" => vec!["FlateDecode".into()] },
                &stored,
                true,
            ),
            (dictionary! { "Filter" => "FlateDecode" }, &cut_off, false),
            (dictionary! { "Filter" => (5, 0) }, &data, false),
            (
                dictionary! { "Filter" => Vec::<Object>::new() },
                &data,
                false,
            ),
            (dictionary! { "Filter" => "LZWDecode" }, &data, false),
        ] {
            let before = Stream::new(dict, content.clone());
            let mut after = before.clone();
            repack(&mut after);
            if is_repacked {
                assert!(after.content.len() < 200, "{before:?}");
                assert_eq!(inflate(&after.content).unwrap(), data);
                assert_eq!(
                    after.dict.get(b"DecodeParms").ok(),
                    before.dict.get(b"DecodeParms").ok()
                );
            } else {
                assert_eq!(after, before);
            }
        }
    }

    #[test]
    fn unpacking_refuses_settings_in_other_objects() {
        let stream = |parms: Object| {
            let dict = dictionary! { "Filter" => "FlateDecode", "DecodeParms" => parms };
            Stream::new(dict, deflate(b"\0abc\0def"))
        };
        let predictor = || dictionary! { "Predictor" => 15, "Columns" => 3 };
        assert_eq!(unpack(&stream(predictor().into())).unwrap(), b"abcdef");
        let brotli = dictionary! { "Filter" => "BrotliDecode" };
        let mut brotli = Stream::new(brotli, b"\x0b\x01\x80abc\x03".to_vec());
        assert_eq!(unpack(&brotli).unwrap(), b"abc");
        brotli.dict.set("DecodeParms", predictor());
        assert_eq!(unpack(&brotli), None);
        let unfiltered = Stream::new(dictionary! { "Filter" => vec![] }, b"abc".to_vec());
        assert_eq!(unpack(&unfiltered).unwrap(), b"abc");
        let mut nested = predictor();
        nested.set("Columns", (7, 0));
        for parms in [
            (6, 0).into(),
            vec![Object::Reference((6, 0))].into(),
            nested.into(),
        ] {
            assert_eq!(unpack(&stream(parms)), None);
        }
    }

    #[test]
    fn scans_keep_the_smallest_encoding() {
        let mut doc = load(&tagged_pdf()).unwrap();
        // noise that repeats every 64 rows, which only Flate finds
        let mut noise = 1_u32;
        let mut random = || {
            noise = noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (noise >> 16) as u8
        };
        let tile: Vec<_> = (0..64 * 200).map(|_| random()).collect();
        let is_scan = |stream: &Stream| stream.dict.has(b"Width");
        for stream in doc
            .objects
            .values_mut()
            .filter_map(|obj| obj.as_stream_mut().ok())
        {
            if is_scan(stream) {
                stream.dict.set("Width", 1600);
                stream.dict.set("Height", 1600);
                stream.dict.set("BitsPerComponent", 1);
                stream.set_content(tile.repeat(25));
            }
        }
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let doc = load(&compress(&pdf, &LOSSLESS).unwrap().0).unwrap();
        let mut streams = doc.objects.values().filter_map(|obj| obj.as_stream().ok());
        let scan = streams.find(|stream| is_scan(stream)).unwrap();
        assert_eq!(scan.filters().unwrap(), [b"FlateDecode"]);
    }

    #[test]
    fn object_table_is_compressed_and_still_readable() {
        let mut doc = load(&tagged_pdf()).unwrap();
        let notes: Vec<_> = (0..3000)
            .map(|idx| Object::Reference(doc.add_object(idx)))
            .collect();
        doc.catalog_mut().unwrap().set("Notes", notes);
        // stray entries must not displace those that follow
        let mut trailer = dictionary! { "Length" => 1, "DecodeParms" => dictionary! {} };
        trailer.extend(&doc.trailer);
        doc.trailer = trailer;
        doc.reference_table.cross_reference_type = XrefType::CrossReferenceTable;
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let small = compress(&pdf, &LOSSLESS).unwrap().0;
        // the objects take about 25 kB, an uncompressed table would add 21 kB
        assert!(small.len() < 30_000, "{}", small.len());
        // lopdf repairs a table that lacks its root or has two settings, other readers don't
        let table = small.windows(5).rposition(|part| part == b"/XRef").unwrap();
        let start = small[..table].windows(4).rposition(|part| part == b" obj");
        let table = String::from_utf8_lossy(&small[start.unwrap()..]);
        for entry in ["/Root ", "/DecodeParms", "/Length "] {
            assert_eq!(table.matches(entry).count(), 1, "{entry}");
        }
        let after = load(&small).unwrap();
        let notes = after.catalog().unwrap().get(b"Notes").unwrap();
        for (idx, note) in notes.as_array().unwrap().iter().enumerate() {
            let note = after.get_object(note.as_reference().unwrap()).unwrap();
            assert_eq!(note.as_i64().unwrap(), idx as i64);
        }
    }

    // A page with every kind of image, uncompressed where possible so damage reaches everything.
    fn varied_pdf() -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let side = 80_usize;
        let image = |space: Object, depth: i64, filter: Option<&str>, data: Vec<u8>| {
            let mut dict = dictionary! {
                "Type" => "XObject", "Subtype" => "Image", "Width" => side as i64,
                "Height" => side as i64, "ColorSpace" => space, "BitsPerComponent" => depth,
            };
            if let Some(filter) = filter {
                dict.set("Filter", filter);
            }
            Stream::new(dict, data)
        };
        let shades = |channels: usize| -> Vec<u8> {
            let shade = |idx| {
                let (x, y) = (idx / channels % side, idx / channels / side);
                (x * x / 9 + y * 3 + idx % channels * 20) as u8
            };
            (0..side * side * channels).map(shade).collect()
        };
        let busy: Vec<_> = (0..side * side * 3)
            .map(|idx| (idx * idx / 7) as u8)
            .collect();
        let mut jpeg = Vec::new();
        let encoder = jpeg_encoder::Encoder::new(&mut jpeg, 80);
        let px = side as u16;
        encoder
            .encode(&busy, px, px, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let rgb = Object::from("DeviceRGB");
        let gray = Object::from("DeviceGray");
        let palette = Object::string_literal(shades(3)[..768].to_vec());
        let palette = vec!["Indexed".into(), rgb.clone(), 255.into(), palette];
        let mask = doc.add_object(image(gray.clone(), 8, None, shades(1)));
        let mut masked = image(rgb.clone(), 8, None, shades(3));
        masked.dict.set("SMask", mask);
        let mut fax = image(
            gray.clone(),
            1,
            Some("CCITTFaxDecode"),
            vec![0x26, 0xa1, 0x35, 9, 0],
        );
        fax.dict.set(
            "DecodeParms",
            dictionary! { "K" => -1, "Columns" => side as i64 },
        );
        let mut wrapped = ZlibEncoder::new(Vec::new(), Compression::none());
        wrapped.write_all(&jpeg).unwrap();
        let mut wrapped = image(rgb.clone(), 8, None, wrapped.finish().unwrap());
        let filters = vec!["FlateDecode".into(), "DCTDecode".into()];
        wrapped.dict.set("Filter", filters);
        let images = [
            masked,
            fax,
            image(rgb, 8, Some("DCTDecode"), jpeg),
            wrapped,
            image(palette.into(), 8, None, shades(1)),
            image(gray, 1, None, shades(1)[..side * side / 8].to_vec()),
        ];
        let mut xobjects = Dictionary::new();
        let mut content = String::from("q 20 0 0 20 0 0 cm");
        for (idx, image) in images.into_iter().enumerate() {
            xobjects.set(format!("I{idx}"), doc.add_object(image));
            write!(content, " /I{idx} Do").unwrap();
        }
        let form = dictionary! {
            "Subtype" => "Form", "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 0.into(), 0.into()],
            "Resources" => dictionary! { "XObject" => xobjects.clone() },
        };
        xobjects.set(
            "F",
            doc.add_object(Stream::new(form, content.clone().into_bytes())),
        );
        let content = doc.add_object(Stream::new(
            dictionary! {},
            (content + " /F Do Q").into_bytes(),
        ));
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "Resources" => dictionary! { "XObject" => xobjects },
            "MediaBox" => vec![0.into(), 0.into(), 72.into(), 72.into()],
        });
        let kids = vec![page.into()];
        doc.set_object(
            pages,
            dictionary! { "Type" => "Pages", "Count" => 1, "Kids" => kids },
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages });
        doc.trailer.set("Root", catalog);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        pdf
    }

    #[test]
    fn images_get_the_smallest_lossless_encoding() {
        let small = compress(&varied_pdf(), &LOSSLESS).unwrap();
        let doc = load(&small.0).unwrap();
        let images = doc.objects.values().filter_map(|object| {
            let image = object.as_stream().ok()?;
            image.dict.has(b"Width").then_some(image)
        });
        let mut encodings: Vec<_> = images
            .map(|image| {
                let filters = image.filters().unwrap().concat();
                let filters = String::from_utf8(filters).unwrap();
                let is_progressive = image.content.windows(2).any(|part| part == [0xff, 0xc2]);
                match filters.as_str() {
                    "FlateDecode" if image.dict.has(b"DecodeParms") => "predicted".to_owned(),
                    "DCTDecode" if is_progressive => "progressive".to_owned(),
                    _ => filters,
                }
            })
            .collect();
        encodings.sort();
        // both JPEGs were the same, one had another encoding on top
        let expected = [
            "CCITTFaxDecode",
            "FlateDecode",
            "predicted",
            "predicted",
            "predicted",
            "progressive",
        ];
        assert_eq!(encodings, expected);
    }

    // Set FUZZ_RUNS to try more than a few, e.g. after changing how something is read.
    #[test]
    fn damaged_pdfs_never_crash() {
        let runs = std::env::var("FUZZ_RUNS").map_or(400, |runs| runs.parse().unwrap());
        let pdf = varied_pdf();
        let (n_ok, n_refused): (Vec<_>, Vec<_>) = (0_u64..runs)
            .into_par_iter()
            .map(|run| {
                let mut state = run.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
                let mut random = |below: usize| {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    (state >> 20) as usize % below
                };
                let mut damaged = pdf.clone();
                for _ in 0..=random(4) {
                    let at = random(pdf.len());
                    damaged[at] = match random(4) {
                        0 => random(256) as u8,
                        1 => b'0' + random(10) as u8,
                        2 => damaged[at] ^ 1 << random(8),
                        _ => damaged[random(pdf.len())],
                    };
                }
                let images = ImageMode::value_variants()[random(5)];
                let options = Options { images, ..LOSSLESS };
                let Ok(result) = std::panic::catch_unwind(|| compress(&damaged, &options)) else {
                    let file = std::env::temp_dir().join(format!("crash-{run}.pdf"));
                    std::fs::write(&file, damaged).unwrap();
                    panic!("run {run} with {images:?} crashed, see {}", file.display());
                };
                result.is_ok_and(|small| {
                    let small = load(&small.0).unwrap_or_else(|err| panic!("run {run}: {err}"));
                    assert_eq!(small.get_pages().len(), 1, "run {run}");
                    true
                })
            })
            .partition(|&is_ok| is_ok);
        // both outcomes have to be common for this to test much
        let [n_ok, n_refused] = [n_ok, n_refused].map(|runs| runs.len());
        assert!(
            n_ok * 10 > n_refused && n_refused * 50 > n_ok,
            "{n_ok} ok, {n_refused} refused"
        );
    }
}
