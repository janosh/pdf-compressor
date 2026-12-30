//! Shrinks PDFs without changing how they look: repacks compressed data, merges duplicate
//! streams, drops unreachable objects and stores the rest in object streams. Image
//! recompression, the only lossy step, is opt-in and lives in `images`.

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::sync::{Mutex, PoisonError};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use lopdf::{Document, LoadOptions, Object, ObjectId, SaveOptions, Stream};
use rayon::prelude::*;

use crate::Result;
use crate::images::{self, ImageMode, Skipped, dimensions};
use crate::{fonts, jpeg, png, scans};

/// Called with what's being done and how many percent of that are.
pub type Progress<'a> = &'a (dyn Fn(&str, u64) + Sync);

#[derive(Clone, Copy)]
pub struct Options<'a> {
    pub images: ImageMode,
    /// Remove the accessibility structure screen readers use.
    pub strip_tags: bool,
    pub password: Option<&'a str>,
    pub progress: Progress<'a>,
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
    let mut doc = Document::load_mem_with_options(pdf, load.clone())
        .or_else(|err| match tidy_header(pdf) {
            Some(pdf) => Document::load_mem_with_options(&pdf, load).map_err(|_| err),
            None => Err(err),
        })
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
    reserve_missing_objects(&mut doc)?;
    doc.prune_objects();
    let progress = options.progress;
    // stays readable for tools that scan files for it
    let about = doc.catalog().and_then(|catalog| catalog.get(b"Metadata"));
    let about = about.and_then(Object::as_reference).ok();
    let repack = |id, stream: &Stream| {
        let new = (Some(id) != about).then(|| repack(stream))??;
        Some((id, Object::Stream(new)))
    };
    let repacked = map_streams(&doc, "repacking", progress, |_| true, repack);
    doc.objects.extend(repacked);
    // these have to beat repacked data
    let skipped = images::shrink(&mut doc, options.images, progress);
    scans::shrink(&mut doc, progress);
    fonts::shrink(&mut doc, progress);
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

// Some programs write a space after the PDF version, which lopdf doesn't accept in strict mode.
// None if there is none. Objects have to keep their positions.
fn tidy_header(pdf: &[u8]) -> Option<Vec<u8>> {
    let line_len = pdf.iter().position(|byte| b"\r\n".contains(byte))?;
    let version_len = pdf[..line_len].iter().position(|byte| *byte == b' ')?;
    let mut pdf = pdf.to_vec();
    pdf[version_len..line_len].fill(b'\n');
    Some(pdf)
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

/// Most pixels to work on at once unless a single image has more. Takes up to 2 GB.
const MAX_PIXELS: usize = 150_000_000;

// Split items with these numbers of pixels into groups small enough to be worked on at once.
fn batches<T>(mut items: Vec<(usize, T)>) -> Vec<Vec<T>> {
    items.sort_by_key(|&(n_pixels, _)| Reverse(n_pixels));
    let (mut batches, mut left) = (Vec::new(), 0);
    for (n_pixels, item) in items {
        if batches.is_empty() || n_pixels > left {
            batches.push(Vec::new());
            left = MAX_PIXELS;
        }
        left = left.saturating_sub(n_pixels);
        batches.last_mut().expect("just added").push(item);
    }
    batches
}

/// Results of `work` on all wanted streams, in any order. Works on many at once, but only on a few
/// large images, since these need a lot of memory.
pub fn map_streams<T: Send>(
    doc: &Document,
    step: &str,
    progress: Progress,
    is_wanted: impl Fn(&Stream) -> bool,
    work: impl Fn(ObjectId, &Stream) -> Option<T> + Sync,
) -> Vec<T> {
    let streams = doc.objects.iter().filter_map(|(&id, object)| {
        let stream = object.as_stream().ok().filter(|stream| is_wanted(stream))?;
        // other streams need roughly as much memory per compressed byte as images do per pixel
        let size = dimensions(&stream.dict);
        let n_pixels = size.map_or(stream.content.len(), |(width, height)| width * height);
        Some((n_pixels, (id, stream)))
    });
    let streams: Vec<_> = streams.collect();
    let sizes = streams
        .iter()
        .map(|(_, (_, stream))| stream.content.len() as u64);
    let total = sizes.sum::<u64>().max(1);
    let done = Mutex::new(0);
    let work = |(id, stream): (ObjectId, &Stream)| {
        let result = work(id, stream);
        let mut done = done.lock().unwrap_or_else(PoisonError::into_inner);
        let before = *done * 100 / total;
        *done += stream.content.len() as u64;
        let after = *done * 100 / total;
        if after > before {
            progress(step, after);
        }
        result
    };
    let batches = batches(streams).into_iter();
    batches
        .flat_map(|batch| batch.into_par_iter().filter_map(work).collect::<Vec<_>>())
        .collect()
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

pub fn resolve<'a>(doc: &'a Document, object: Option<&'a Object>) -> Option<&'a Object> {
    doc.dereference(object?).ok().map(|(_, object)| object)
}

pub fn inflate(data: &[u8]) -> Option<Vec<u8>> {
    let mut inflated = Vec::new();
    let mut decoder = ZlibDecoder::new(data).take(MAX_SIZE as u64 + 1);
    let size = decoder.read_to_end(&mut inflated).ok()?;
    (size <= MAX_SIZE).then_some(inflated)
}

// The same stream in fewer bytes. None if it wouldn't shrink or is damaged.
fn repack(stream: &Stream) -> Option<Stream> {
    let has_settings = stream.dict.has(b"DecodeParms");
    let filters = stream.filters().unwrap_or_default();
    let has_filter = stream.dict.has(b"Filter");
    let is_smaller = |new: &Stream| new.content.len() < stream.content.len();
    let data = match filters[..] {
        [] if !has_filter => Cow::from(&stream.content),
        [b"FlateDecode" | b"Fl"] => inflate(&stream.content)?.into(),
        [b"DCTDecode"] => {
            let jpeg = jpeg::repack(&stream.content)?;
            return Some(Stream::new(stream.dict.clone(), jpeg));
        }
        [b"FlateDecode", b"DCTDecode"] if !has_settings => {
            let jpeg = inflate(&stream.content)?;
            let jpeg = jpeg::repack(&jpeg).unwrap_or(jpeg);
            let mut new = Stream::new(stream.dict.clone(), jpeg);
            new.dict.set("Filter", "DCTDecode");
            return Some(new).filter(is_smaller);
        }
        _ => return None,
    };
    // Any predictor in /DecodeParms stays, its rows compress better than plain ones
    let mut new = Stream::new(stream.dict.clone(), deflate(&data));
    if !has_filter {
        new.dict.remove(b"DecodeParms");
        new.dict.set("Filter", "FlateDecode");
    }
    if !is_smaller(&new) {
        new = stream.clone();
    }
    if !has_filter || !has_settings {
        png::shrink(&mut new, &data);
    }
    Some(new).filter(is_smaller)
}

// References to missing objects count as null, except that readers show a blank page for a missing
// page. Since new objects get the next free numbers, such references could end up pointing at one
// of them, so they all get a number that stays free.
fn reserve_missing_objects(doc: &mut Document) -> Result<()> {
    let ids: HashSet<_> = doc.objects.keys().copied().collect();
    let missing = doc.try_new_object_id().map_err(|err| err.to_string())?;
    doc.traverse_objects(|object| {
        if let Object::Reference(id) = object
            && !ids.contains(id)
        {
            *id = missing;
        }
    });
    Ok(())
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
    use std::panic::{AssertUnwindSafe, catch_unwind};

    use clap::ValueEnum;
    use lopdf::xref::XrefType;
    use lopdf::{Dictionary, dictionary};

    use super::*;

    const LOSSLESS: Options = Options {
        images: ImageMode::Keep,
        strip_tags: false,
        password: None,
        progress: &|_, _| {},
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
    fn harmless_flaws_before_the_first_object_are_accepted() {
        let pdf = tagged_pdf();
        let expected = compress(&pdf, &LOSSLESS).unwrap().0;
        let bom = [b"\xef\xbb\xbf", &pdf[..]].concat();
        assert_eq!(compress(&bom, &LOSSLESS).unwrap().0, expected);
        // the comment after the version can give a byte to the space
        assert!(pdf.starts_with(b"%PDF-1.5\n%"));
        let mut spaced = pdf.clone();
        spaced[8..11].copy_from_slice(b" \n%");
        assert!(
            load(&spaced).is_err(),
            "lopdf reads it, tidy_header isn't needed anymore"
        );
        assert_eq!(compress(&spaced, &LOSSLESS).unwrap().0, expected);
        for broken in [&b"PDF-1.4"[..], b"%PDF-", b"%PDF-1.4 \nabc", b""] {
            let err = compress(broken, &LOSSLESS).err().unwrap();
            assert!(err.starts_with("can't read PDF"), "{err}");
        }
    }

    #[test]
    fn references_to_missing_objects_never_point_at_new_ones() {
        let mut doc = load(&tagged_pdf()).unwrap();
        // the first number after the highest one is taken by this PDF's object table
        let missing: Vec<Object> = (2..10).map(|idx| (doc.max_id + idx, 0).into()).collect();
        let page = doc.get_pages()[&1];
        let page_tree = doc.catalog().unwrap().get(b"Pages").unwrap();
        let page_tree = page_tree.as_reference().unwrap();
        doc.get_dictionary_mut(page)
            .unwrap()
            .set("Annots", missing.clone());
        let kids = vec![page.into(), missing[0].clone()];
        doc.get_dictionary_mut(page_tree).unwrap().set("Kids", kids);
        doc.trailer.set("Info", missing[0].clone());
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let doc = load(&compress(&pdf, &LOSSLESS).unwrap().0).unwrap();
        assert_eq!(doc.get_pages().len(), 2, "readers show a blank page");
        let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
        let mut references = page.get(b"Annots").unwrap().as_array().unwrap().clone();
        assert_eq!(references.len(), 8);
        references.extend([
            doc.get_pages()[&2].into(),
            doc.trailer.get(b"Info").unwrap().clone(),
        ]);
        for reference in references {
            assert!(!doc.has_object(reference.as_reference().unwrap()));
        }
    }

    #[test]
    fn only_metadata_of_the_whole_pdf_stays_readable() {
        let mut doc = load(&tagged_pdf()).unwrap();
        let mut add = |text: &str| {
            let dict = dictionary! { "Type" => "Metadata", "Subtype" => "XML" };
            doc.add_object(Stream::new(dict, text.repeat(100).into_bytes()))
        };
        let (about_pdf, about_image) = (add("about the PDF "), add("about an image "));
        doc.catalog_mut().unwrap().set("Metadata", about_pdf);
        let page = doc.get_pages()[&1];
        doc.get_dictionary_mut(page)
            .unwrap()
            .set("Metadata", about_image);
        let mut pdf = Vec::new();
        doc.save_to(&mut pdf).unwrap();
        let small = compress(&pdf, &LOSSLESS).unwrap().0;
        let contains = |text: &[u8]| small.windows(text.len()).any(|part| part == text);
        assert!(contains(b"about the PDF"));
        assert!(!contains(b"about an image"));
        let doc = load(&small).unwrap();
        let page = doc.get_dictionary(doc.get_pages()[&1]).unwrap();
        let about = page.get(b"Metadata").unwrap().as_reference().unwrap();
        let about = doc.get_object(about).unwrap().as_stream().unwrap();
        assert!(unpack(about).unwrap().starts_with(b"about an image"));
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
            let after = repack(&before);
            if is_repacked {
                let after = after.unwrap();
                assert!(after.content.len() < 200, "{before:?}");
                assert_eq!(inflate(&after.content).unwrap(), data);
                assert_eq!(
                    after.dict.get(b"DecodeParms").ok(),
                    before.dict.get(b"DecodeParms").ok()
                );
            } else {
                assert!(after.is_none(), "{before:?}");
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

    // A font that readers have to provide and an embedded one.
    fn fonts(doc: &mut Document) -> Dictionary {
        let font =
            dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica" };
        let file = crate::fonts::tests::type_1_font();
        let file = Stream::new(dictionary! { "Length1" => 1 }, file);
        let descriptor = dictionary! {
            "Type" => "FontDescriptor", "FontName" => "Test", "Flags" => 4,
            "FontFile" => doc.add_object(file),
        };
        let embedded = dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Test", "FirstChar" => 65,
            "LastChar" => 66, "Widths" => vec![700.into(), 500.into()],
            "FontDescriptor" => doc.add_object(descriptor),
        };
        dictionary! { "T" => font, "E" => embedded }
    }

    // A page with text, lines and every kind of image in a row, drawn at 480 and again at 240 dpi.
    // Uncompressed where possible so damage reaches everything.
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
        // 1 bit per pixel
        let is_white =
            |idx: usize| (idx % side).abs_diff(40).pow(2) + (idx / side).abs_diff(40).pow(2) > 900;
        let byte = |idx| (0..8).fold(0, |byte, bit| byte << 1 | u8::from(is_white(idx * 8 + bit)));
        let disk = (0..side * side / 8).map(byte).collect();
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
            image(gray, 1, None, disk),
        ];
        let mut xobjects = Dictionary::new();
        let mut content = String::from("q 12 0 0 12 0 0 cm");
        for (idx, image) in images.into_iter().enumerate() {
            xobjects.set(format!("I{idx}"), doc.add_object(image));
            write!(content, " /I{idx} Do 1 0 0 1 1 0 cm").unwrap();
        }
        content += " Q";
        let matrix = [2, 0, 0, 2, 0, 12].map(Object::from).to_vec();
        let form = dictionary! {
            "Subtype" => "Form", "Matrix" => matrix,
            "BBox" => [0, 0, 72, 12].map(Object::from).to_vec(),
            "Resources" => dictionary! { "XObject" => xobjects.clone() },
        };
        let form = Stream::new(form, content.clone().into_bytes());
        xobjects.set("F", doc.add_object(form));
        content += " /F Do 0 0 1 RG 2 38 m 140 44 l S BT /T 12 Tf 4 48 Td (Some text) Tj \
            /E 12 Tf 60 0 Td (ABA) Tj ET";
        let content = doc.add_object(Stream::new(dictionary! {}, content.into_bytes()));
        let fonts = fonts(&mut doc);
        let pages = doc.new_object_id();
        let page = doc.add_object(dictionary! {
            "Type" => "Page", "Parent" => pages, "Contents" => content,
            "Resources" => dictionary! {
                "XObject" => xobjects, "Font" => fonts,
            },
            "MediaBox" => vec![0.into(), 0.into(), 144.into(), 62.into()],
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
            "JBIG2Decode",
            "predicted",
            "predicted",
            "predicted",
            "progressive",
        ];
        assert_eq!(encodings, expected);
    }

    // Red, green and blue of every pixel on the only page.
    fn render(pdf: Vec<u8>) -> Vec<u8> {
        use hayro::hayro_interpret::InterpreterSettings;
        use hayro::hayro_syntax::Pdf;
        use hayro::vello_cpu::color::palette::css::WHITE;

        let pdf = Pdf::new(pdf).unwrap();
        let scale = hayro::PixmapSettings {
            x_scale: 4.0,
            y_scale: 4.0,
            bg_color: WHITE,
        };
        let page = hayro::render(
            &pdf.pages()[0],
            &hayro::RenderCache::new(),
            &InterpreterSettings::default(),
            &hayro::RenderSettings::default(),
            &scale,
        );
        let pixels = page.data_as_u8_slice().as_chunks::<4>().0;
        pixels.iter().flat_map(|&[r, g, b, _]| [r, g, b]).collect()
    }

    #[test]
    fn pages_look_the_same() {
        let pdf = varied_pdf();
        let before = render(pdf.clone());
        let row_len = 144 * 4 * 3;
        // text and lines, large images, small images
        for rows in [0..100, 100..200, 200..248] {
            let part = &before[rows.start * row_len..rows.end * row_len];
            let n_drawn = part.iter().filter(|&&value| value < 250).count();
            assert!(n_drawn > 1000, "only {n_drawn} values drawn in {rows:?}");
        }
        for &images in ImageMode::value_variants() {
            let options = Options { images, ..LOSSLESS };
            let small = compress(&pdf, &options).unwrap().0;
            let has_cff = |object: &Object| {
                let dict = object.as_dict();
                dict.is_ok_and(|dict| dict.has(b"FontFile3") && !dict.has(b"FontFile"))
            };
            assert!(load(&small).unwrap().objects.values().any(has_cff));
            let after = render(small);
            assert_eq!(after.len(), before.len());
            let diffs = before.iter().zip(&after).map(|(a, b)| a.abs_diff(*b));
            let diff = diffs.map(f64::from).sum::<f64>() / before.len() as f64;
            if images == ImageMode::Keep {
                assert!(before[100 * row_len..] == after[100 * row_len..]);
            }
            // most images are mere noise, which gets blurred. Text differs a bit since this
            // renderer aligns the embedded font with pixels only once it's converted.
            let limit = if images == ImageMode::Keep { 0.02 } else { 9.0 };
            assert!(diff <= limit, "{images:?} changes values by {diff}");
        }
    }

    #[test]
    fn few_large_images_are_worked_on_at_once() {
        let millions = [0, 50, 200, 90, 0, 60, 149];
        let items = millions.map(|size| (size * 1_000_000, size));
        let expected = [vec![200], vec![149], vec![90, 60], vec![50, 0, 0]];
        assert_eq!(batches(items.to_vec()), expected);
    }

    #[test]
    fn progress_of_every_step_reaches_100_percent() {
        let calls = Mutex::new(Vec::new());
        let options = Options {
            images: ImageMode::Dpi150,
            progress: &|step, percent| calls.lock().unwrap().push((step.to_owned(), percent)),
            ..LOSSLESS
        };
        compress(&varied_pdf(), &options).unwrap();
        let calls = calls.into_inner().unwrap();
        let steps: Vec<_> = calls.chunk_by(|a, b| a.0 == b.0).collect();
        let names = steps.iter().map(|step| step[0].0.as_str());
        let expected = [
            "repacking",
            "recompressing images at 150 dpi",
            "repacking scans",
            "repacking fonts",
        ];
        assert_eq!(names.collect::<Vec<_>>(), expected);
        for step in steps {
            assert!(step.is_sorted_by(|a, b| a.1 < b.1), "{step:?}");
            assert_eq!(step.last().unwrap().1, 100);
        }
    }

    // Set FUZZ_RUNS to try more than a few, FUZZ_START to try others.
    #[test]
    fn damaged_pdfs_never_crash() {
        let setting = |key, default| std::env::var(key).map_or(default, |num| num.parse().unwrap());
        let (start, runs) = (setting("FUZZ_START", 0_u64), setting("FUZZ_RUNS", 400));
        let pdf = varied_pdf();
        let (n_ok, n_refused): (Vec<_>, Vec<_>) = (start..start + runs)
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
                let Ok(result) = catch_unwind(AssertUnwindSafe(|| compress(&damaged, &options)))
                else {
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
