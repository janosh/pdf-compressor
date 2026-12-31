//! Converts Type 1 fonts, which LaTeX embeds, to CFF. Both store the same outlines and hints, but
//! Type 1 encrypts them, which keeps them from being compressed. TrueType fonts lose the parts that
//! PDF readers don't use.
//!
//! Follows Adobe's "Type 1 Font Format" and technical notes 5176 (CFF) and 5177 (Type 2
//! charstrings). Fonts with anything unusual stay as they are.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use lopdf::{Document, Object, Stream, dictionary};

use crate::pdf::{Progress, deflate, map_streams, unpack};

/// Shrink embedded Type 1 and TrueType fonts.
pub fn shrink(doc: &mut Document, progress: Progress) {
    let file = |object: &Object, key: &[u8]| {
        let file = object.as_dict().ok()?.get(key).ok()?;
        file.as_reference().ok()
    };
    let files = |key: &[u8]| -> HashSet<_> {
        let files = doc.objects.values().filter_map(|object| file(object, key));
        files.collect()
    };
    let (type_1, true_type) = (files(b"FontFile"), files(b"FontFile2"));
    let repack = |id, stream: &Stream| {
        let font = if type_1.contains(&id) {
            convert(&unpack(stream)?)?
        } else if true_type.contains(&id) {
            drop_unused_tables(&unpack(stream)?)?
        } else {
            return None;
        };
        let data = deflate(&font);
        (data.len() < stream.content.len()).then_some((id, font.len(), data))
    };
    let fonts = map_streams(doc, "repacking fonts", progress, |_| true, repack);
    let mut converted = HashMap::new();
    for (id, len, data) in fonts {
        if type_1.contains(&id) {
            let dict = dictionary! { "Subtype" => "Type1C", "Filter" => "FlateDecode" };
            converted.insert(id, doc.add_object(Stream::new(dict, data)));
        } else if let Some(Object::Stream(font)) = doc.objects.get_mut(&id) {
            font.dict.remove(b"DecodeParms");
            font.dict.set("Filter", "FlateDecode");
            font.dict.set("Length1", len as i64);
            font.set_content(data);
        }
    }
    for object in doc.objects.values_mut() {
        if let Some(new) = file(object, b"FontFile").and_then(|old| converted.get(&old))
            && let Ok(descriptor) = object.as_dict_mut()
        {
            descriptor.remove(b"FontFile");
            descriptor.set("FontFile3", *new);
        }
    }
}

// === TrueType ===

/// Tables for typing text, such as kerning, names and signatures. PDFs store the position of each
/// glyph instead.
const UNUSED_TABLES: [&[u8]; 6] = [b"DSIG", b"GPOS", b"MATH", b"Zapf", b"kern", b"name"];

// None if there are no such tables or the font is damaged.
fn drop_unused_tables(font: &[u8]) -> Option<Vec<u8>> {
    let n_tables = u16::from_be_bytes(*font.get(4..6)?.as_array()?);
    let entries = font.get(12..12 + 16 * usize::from(n_tables))?;
    let mut entries = entries.as_chunks::<16>().0.to_vec();
    entries.retain(|entry| !UNUSED_TABLES.contains(&&entry[..4]));
    let n_kept = entries.len() as u16;
    // real fonts have about 20 tables
    if n_kept == n_tables || n_tables > 999 {
        return None;
    }
    // for finding tables by bisection
    let n_steps = n_kept.checked_ilog2()? as u16;
    let covered = 16 << n_steps;
    let mut out = font[..4].to_vec();
    for number in [n_kept, covered, n_steps, 16 * n_kept - covered] {
        out.extend(number.to_be_bytes());
    }
    let (mut tables, mut head) = (Vec::new(), None);
    for mut entry in entries {
        let [start, len] = [8, 12].map(|at| {
            let number = entry[at..at + 4].as_array().expect("4 bytes");
            u32::from_be_bytes(*number) as usize
        });
        let position = (12 + 16 * usize::from(n_kept) + tables.len()) as u32;
        entry[8..12].copy_from_slice(&position.to_be_bytes());
        out.extend(entry);
        if entry[..4] == *b"head" {
            head = Some(position as usize);
        }
        tables.extend(font.get(start..start + len)?);
        tables.resize(tables.len().next_multiple_of(4), 0);
        // tables may share data, which would be repeated here
        if tables.len() > font.len() {
            return None;
        }
    }
    out.extend(tables);
    // a number in this table makes the whole font add up to a fixed sum
    let missing = CHECKSUM.wrapping_sub(checksum(&out));
    let number = out.get_mut(head? + 8..)?.first_chunk_mut::<4>()?;
    *number = u32::from_be_bytes(*number)
        .wrapping_add(missing)
        .to_be_bytes();
    Some(out)
}

const CHECKSUM: u32 = 0xB1B0_AFBA;

fn checksum(font: &[u8]) -> u32 {
    let numbers = font.as_chunks::<4>().0.iter();
    numbers.fold(0, |sum, number| {
        sum.wrapping_add(u32::from_be_bytes(*number))
    })
}

// === Type 1 parser ===

/// Splits PostScript into words, names like `/this`, brackets and text in parentheses.
#[derive(Clone)]
struct Tokens<'a>(&'a [u8]);

impl<'a> Iterator for Tokens<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        self.0 = self.0.trim_ascii_start();
        while self.0.first()? == &b'%' {
            let end = self.0.iter().position(|byte| b"\r\n".contains(byte))?;
            self.0 = self.0[end..].trim_ascii_start();
        }
        let is_end = |byte: &u8| byte.is_ascii_whitespace() || b"[]{}()/%".contains(byte);
        let len = match self.0[0] {
            b'(' => text_len(self.0)?,
            b'[' | b']' | b'{' | b'}' | b')' => 1,
            _ => 1 + self.0[1..].iter().take_while(|byte| !is_end(byte)).count(),
        };
        self.0.split_off(..len)
    }
}

// Text in parentheses may contain more of them, unpaired ones after a backslash.
fn text_len(text: &[u8]) -> Option<usize> {
    let mut depth = 0;
    let mut bytes = text.iter().enumerate();
    loop {
        match bytes.next()? {
            (_, b'\\') => drop(bytes.next()),
            (_, b'(') => depth += 1,
            (idx, b')') if depth == 1 => return Some(idx + 1),
            (_, b')') => depth -= 1,
            _ => {}
        }
    }
}

impl<'a> Tokens<'a> {
    // None unless exactly these words follow.
    fn expect(&mut self, words: &str) -> Option<()> {
        let mut words = words.split(' ').map(str::as_bytes);
        words.all(|word| self.next() == Some(word)).then_some(())
    }

    fn name(&mut self) -> Option<&'a [u8]> {
        self.next()?.strip_prefix(b"/")
    }

    // Binary data after its length and an operator that reads it.
    fn binary(&mut self) -> Option<&'a [u8]> {
        let len = parse(self.next()?)?;
        self.next()?;
        self.0.split_off(..=len)?.get(1..)
    }
}

fn parse<T: std::str::FromStr>(word: &[u8]) -> Option<T> {
    str::from_utf8(word).ok()?.parse().ok()
}

/// What follows each name, for every time it's there.
type Settings<'a> = HashMap<&'a [u8], Vec<Tokens<'a>>>;

// A number or several in brackets. Empty if undefined, None if defined more than once, so that code
// picks one.
fn numbers(settings: &Settings, name: &[u8]) -> Option<Vec<f64>> {
    let mut value = match settings.get(name).map(Vec::as_slice) {
        None => return Some(Vec::new()),
        Some([value]) => value.clone(),
        Some(_) => return None,
    };
    let number = |word: &[u8]| match word {
        b"false" => Some(0.0),
        b"true" => Some(1.0),
        _ => parse(word).filter(|number: &f64| number.is_finite()),
    };
    match value.next()? {
        b"[" | b"{" => {
            let words = value.take_while(|word| !matches!(*word, b"]" | b"}"));
            words.map(number).collect()
        }
        word => Some(vec![number(word)?]),
    }
}

fn decrypt(data: &[u8], mut key: u32) -> Vec<u8> {
    let decrypt = |&byte| {
        let plain = byte ^ (key >> 8) as u8;
        key = ((key + u32::from(byte)) * 52845 + 22719) & 0xffff;
        plain
    };
    data.iter().map(decrypt).collect()
}

fn convert(font: &[u8]) -> Option<Vec<u8>> {
    let start = b"currentfile eexec";
    let split = font.windows(start.len()).position(|part| part == start)?;
    let private = decrypt(font[split + start.len()..].trim_ascii_start(), 55665);
    let public = font[..split].strip_prefix(b"%!")?;
    let font = [b"%", public, private.get(4..)?].concat();

    let mut tokens = Tokens(&font);
    let (mut settings, mut subroutines) = (Settings::new(), HashMap::new());
    let (mut glyphs, mut depth) = (Vec::new(), 0);
    // a font that ends before its glyphs do is cut off
    loop {
        let token = tokens.next()?;
        let has_glyphs = settings.contains_key(&b"/CharStrings"[..]);
        match token {
            b"end" if has_glyphs => break,
            [b'/', name @ ..] if has_glyphs => glyphs.push((name, tokens.binary()?)),
            // may never run
            b"/Encoding" if depth > 0 => return None,
            b"{" => depth += 1,
            b"}" => depth -= 1,
            [b'/', ..] => settings.entry(token).or_default().push(tokens.clone()),
            b"dup" if !has_glyphs && settings.contains_key(&b"/Subrs"[..]) => {
                let idx: i64 = parse(tokens.next()?)?;
                // some fonts have two sets for different resolutions
                if subroutines.insert(idx, tokens.binary()?).is_some() {
                    return None;
                }
            }
            _ => {}
        }
    }

    // fonts with several masters are blended by code, others may be drawn as lines
    let paint = numbers(&settings, b"/PaintType")?;
    if paint.iter().any(|kind| *kind != 0.0) || settings.contains_key(&b"/WeightVector"[..]) {
        return None;
    }
    let n_random = numbers(&settings, b"/lenIV")?;
    let n_random = n_random.first().map_or(4, |len| *len as i64);
    let n_random = usize::try_from(n_random).ok()?;
    let decrypt = |code: &[u8]| Some(decrypt(code, 4330).get(n_random..)?.to_vec());
    let subroutines = subroutines.into_iter();
    let subroutines = subroutines.map(|(idx, code)| Some((idx, decrypt(code)?)));
    let subroutines = subroutines.collect::<Option<_>>()?;
    let mut steps_left = MAX_FONT_STEPS;
    let glyphs = glyphs.into_iter().map(|(name, code)| {
        let mut glyph = Glyph::default();
        glyph.run(&decrypt(code)?, &subroutines, &mut steps_left)?;
        Some((name, glyph.finish()?))
    });
    write(&settings, glyphs.collect::<Option<_>>()?)
}

// === Glyphs ===

/// Numbers in glyphs have 16 binary decimals.
type Fixed = i64;

/// A straight part of a glyph that should cover whole pixels: whether it's vertical, its position
/// and thickness.
type Stem = (bool, Fixed, Fixed);
type Stems = BTreeSet<Stem>;

#[derive(Default)]
struct Glyph {
    stack: Vec<Fixed>,
    /// Returned by PostScript code.
    results: Vec<Fixed>,
    width: Fixed,
    /// Empty space left of the glyph.
    margin: Fixed,
    /// Where the next shape starts, relative to the last point.
    offset: [Fixed; 2],
    is_drawing: bool,
    /// Points of two very flat curves, which are straight at small sizes.
    flex: Option<Vec<Fixed>>,
    /// Those that apply to what's drawn next.
    stems: Stems,
    /// Three with equal gaps, as in an m.
    even_stems: Stems,
    /// Drawing operators with their stems and arguments.
    operators: Vec<(u8, Stems, Vec<Fixed>)>,
}

/// Subroutines that call others many times could take forever and fill all memory. Real glyphs and
/// fonts need far less.
const MAX_STEPS: usize = 100_000;
const MAX_FONT_STEPS: usize = 10_000_000;
/// Most arguments a CFF operator may have.
const MAX_ARGS: usize = 48;
/// Second byte of the operator, the only one with two.
const FLEX: u8 = 35;

impl Glyph {
    /// Execute Type 1 code. None if it doesn't finish the glyph.
    fn run(
        &mut self,
        code: &[u8],
        subroutines: &HashMap<i64, Vec<u8>>,
        steps_left: &mut usize,
    ) -> Option<()> {
        let mut calls = vec![code];
        for _ in 0..MAX_STEPS {
            *steps_left = steps_left.checked_sub(1)?;
            let code = calls.last_mut()?;
            let mut next = || code.split_off_first().copied();
            match next() {
                None | Some(11) => drop(calls.pop()),
                Some(10) => calls.push(subroutines.get(&(self.stack.pop()? >> 16))?),
                Some(12) => self.run_escaped(next()?)?,
                Some(14) => return Some(()),
                Some(byte @ ..32) => self.draw(byte)?,
                Some(255) => {
                    let number = i32::from_be_bytes(*code.split_off(..4)?.as_array()?);
                    self.stack.push(Fixed::from(number) << 16);
                }
                Some(byte) => {
                    let byte = Fixed::from(byte);
                    let number = match byte {
                        32..247 => byte - 139,
                        247..251 => (byte - 247) * 256 + Fixed::from(next()?) + 108,
                        _ => (251 - byte) * 256 - Fixed::from(next()?) - 108,
                    };
                    self.stack.push(number << 16);
                }
            }
        }
        None
    }

    fn run_escaped(&mut self, operator: u8) -> Option<()> {
        match operator {
            // a ÷ b, rounded
            12 => {
                let (divisor, number) = (self.stack.pop()?, self.stack.pop()?);
                let ratio = (number as f64 / divisor as f64 * 65536.0).round();
                // CFF can't store larger numbers and adding them up could overflow
                let is_small = ratio.abs() < f64::from(i32::MAX);
                self.stack.push(is_small.then_some(ratio as Fixed)?);
            }
            // PostScript code
            16 => {
                let (code, count) = (self.stack.pop()? >> 16, self.stack.pop()? >> 16);
                let first = self.stack.len().checked_sub(count.try_into().ok()?)?;
                match (code, &self.stack.split_off(first)[..]) {
                    (0, &[size, x, y]) => {
                        let points = self.flex.take()?;
                        let [x1, y1, x2, y2, others @ ..] = &points[..] else {
                            return None;
                        };
                        let args = [&[x1 + x2, y1 + y2], others, &[size]].concat();
                        (args.len() == 13).then(|| self.push(FLEX, &args))?;
                        self.results = vec![y, x];
                    }
                    (1, []) => self.flex = Some(Vec::new()),
                    (2, []) => {}
                    // different hints from here on, set by a subroutine
                    (3, &[subroutine]) => {
                        self.stems.clear();
                        self.results = vec![subroutine];
                    }
                    _ => return None,
                }
            }
            17 => self.stack.push(self.results.pop()?),
            // three stems
            1 | 2 => {
                let stack = std::mem::take(&mut self.stack);
                let (stems, []) = stack.as_chunks() else {
                    return None;
                };
                for &[start, size] in stems {
                    let stem = self.add_stem(operator == 1, start, size)?;
                    self.even_stems.insert(stem);
                }
            }
            // marks dots, has no effect. The other sets the point where flex ends anyway
            0 | 33 => self.stack.clear(),
            _ => return None,
        }
        Some(())
    }

    fn draw(&mut self, operator: u8) -> Option<()> {
        let stack = std::mem::take(&mut self.stack);
        match (operator, &stack[..]) {
            (13, &[margin, width]) => {
                (self.margin, self.width) = (margin, width);
                self.offset = [margin, 0];
            }
            (1 | 3, &[start, size]) => drop(self.add_stem(operator == 3, start, size)?),
            (9, []) => self.is_drawing = false,
            (21, &[x, y]) => self.go(x, y),
            (22, &[x]) => self.go(x, 0),
            (4, &[y]) => self.go(0, y),
            (5, [_, _]) | (6 | 7, [_]) | (8, [_, _, _, _, _, _]) | (30 | 31, [_, _, _, _]) => {
                self.push(operator, &stack);
            }
            _ => return None,
        }
        Some(())
    }

    fn go(&mut self, x: Fixed, y: Fixed) {
        if let Some(points) = &mut self.flex {
            points.extend([x, y]);
        } else {
            self.offset = [self.offset[0] + x, self.offset[1] + y];
            self.is_drawing = false;
        }
    }

    // None if there are more than CFF can store, since every operator gets a copy.
    fn add_stem(&mut self, is_vertical: bool, start: Fixed, size: Fixed) -> Option<Stem> {
        let margin = if is_vertical { self.margin } else { 0 };
        let stem = (is_vertical, start + margin, size);
        self.stems.insert(stem);
        (self.stems.len() < MAX_ARGS).then_some(stem)
    }

    // Add an operator that draws, which has the same number in both formats.
    fn push(&mut self, operator: u8, args: &[Fixed]) {
        if !self.is_drawing {
            let (operator, args) = match std::mem::take(&mut self.offset) {
                [x, 0] => (22, vec![x]),
                [0, y] => (4, vec![y]),
                offset => (21, offset.to_vec()),
            };
            self.operators.push((operator, self.stems.clone(), args));
            self.is_drawing = true;
        }
        // CFF can draw several lines or curves at once
        if let Some((last, stems, last_args)) = self.operators.last_mut()
            && *stems == self.stems
            && last_args.len() + args.len() <= MAX_ARGS
        {
            // those that start horizontally and vertically take turns
            let n_turns = match last {
                5 | 8 => Some(0),
                6 | 7 => Some(last_args.len()),
                30 | 31 => Some(last_args.len() / 4),
                _ => None,
            };
            if n_turns.is_some_and(|n_turns| operator == *last ^ (n_turns % 2) as u8) {
                last_args.extend(args);
                return;
            }
        }
        let operator = (operator, self.stems.clone(), args.to_vec());
        self.operators.push(operator);
    }

    /// The glyph as CFF stores it.
    fn finish(self) -> Option<Vec<u8>> {
        let mut stems = self.even_stems.clone();
        stems.extend(self.operators.iter().flat_map(|(_, stems, _)| stems));
        let has_changes = self.operators.iter().any(|(_, wanted, _)| *wanted != stems);
        let has_masks = has_changes || !self.even_stems.is_empty();
        let mask = |operator: u8, wanted: &Stems| {
            let mut mask = vec![operator];
            mask.resize(1 + stems.len().div_ceil(8), 0);
            for (idx, stem) in stems.iter().enumerate() {
                mask[1 + idx / 8] |= u8::from(wanted.contains(stem)) << (7 - idx % 8);
            }
            mask
        };

        let mut out = Vec::new();
        push_number(&mut out, self.width)?;
        for (is_vertical, plain, masked) in [(false, 1, 18), (true, 3, 23)] {
            let (mut end, mut n_args) = (0, 0);
            for &(_, start, size) in stems.iter().filter(|stem| stem.0 == is_vertical) {
                push_number(&mut out, start - end)?;
                push_number(&mut out, size)?;
                end = start + size;
                n_args += 2;
            }
            // the width is an argument, too
            if n_args >= MAX_ARGS {
                return None;
            } else if n_args > 0 {
                out.push(if has_masks { masked } else { plain });
            }
        }
        if !self.even_stems.is_empty() {
            out.extend(mask(20, &self.even_stems));
        }
        let mut last_stems = None;
        for (operator, stems, args) in &self.operators {
            if has_changes && last_stems.replace(stems) != Some(stems) {
                out.extend(mask(19, stems));
            }
            for &arg in args {
                push_number(&mut out, arg)?;
            }
            if *operator == FLEX {
                out.push(12);
            }
            out.push(*operator);
        }
        out.push(14);
        // the longest that readers have to support
        (out.len() < 1 << 16).then_some(out)
    }
}

fn push_number(out: &mut Vec<u8>, number: Fixed) -> Option<()> {
    let whole = number >> 16;
    if whole << 16 != number {
        out.push(255);
        out.extend(i32::try_from(number).ok()?.to_be_bytes());
        return Some(());
    }
    match whole {
        -107..=107 => out.push((whole + 139) as u8),
        108..=1131 => out.extend(((247 << 8) + whole as u16 - 108).to_be_bytes()),
        -1131..=-108 => out.extend(((251 << 8) + (-whole) as u16 - 108).to_be_bytes()),
        _ => {
            out.push(28);
            out.extend(i16::try_from(whole).ok()?.to_be_bytes());
        }
    }
    Some(())
}

// === CFF writer ===

/// The first names CFF knows by number, starting at 1. Those in Adobe's standard encoding.
const STANDARD_NAMES: &str = "space exclam quotedbl numbersign dollar percent ampersand quoteright \
    parenleft parenright asterisk plus comma hyphen period slash zero one two three four five six \
    seven eight nine colon semicolon less equal greater question at A B C D E F G H I J K L M N O \
    P Q R S T U V W X Y Z bracketleft backslash bracketright asciicircum underscore quoteleft a b \
    c d e f g h i j k l m n o p q r s t u v w x y z braceleft bar braceright asciitilde \
    exclamdown cent sterling fraction yen florin section currency quotesingle quotedblleft \
    guillemotleft guilsinglleft guilsinglright fi fl endash dagger daggerdbl periodcentered \
    paragraph bullet quotesinglbase quotedblbase quotedblright guillemotright ellipsis \
    perthousand questiondown grave acute circumflex tilde macron breve dotaccent dieresis ring \
    cedilla hungarumlaut ogonek caron emdash AE ordfeminine Lslash Oslash OE ordmasculine ae \
    dotlessi lslash oslash oe germandbls";

/// Hinting settings and their operators.
const HINTING: [(&[u8], &[u8]); 14] = [
    (b"/BlueValues", &[6]),
    (b"/OtherBlues", &[7]),
    (b"/FamilyBlues", &[8]),
    (b"/FamilyOtherBlues", &[9]),
    (b"/StdHW", &[10]),
    (b"/StdVW", &[11]),
    (b"/BlueScale", &[12, 9]),
    (b"/BlueShift", &[12, 10]),
    (b"/BlueFuzz", &[12, 11]),
    (b"/StemSnapH", &[12, 12]),
    (b"/StemSnapV", &[12, 13]),
    (b"/LanguageGroup", &[12, 17]),
    (b"/ExpansionFactor", &[12, 18]),
    (b"/ForceBold", &[12, 14]),
];

// Which glyph shows each character unless the PDF says so. None if any other code is involved.
fn characters(mut encoding: Tokens<'_>) -> Option<BTreeMap<u8, &[u8]>> {
    encoding.expect("256 array")?;
    let mut names = BTreeMap::new();
    loop {
        match encoding.next()? {
            b"def" => return Some(names),
            b"readonly" => {}
            b"0" if names.is_empty() => {
                encoding.expect("1 255 { 1 index exch /.notdef put } for")?;
            }
            b"dup" => {
                names.insert(parse(encoding.next()?)?, encoding.name()?);
                encoding.expect("put")?;
            }
            _ => return None,
        }
    }
}

fn write(settings: &Settings, mut glyphs: Vec<(&[u8], Vec<u8>)>) -> Option<Vec<u8>> {
    // some programs change settings by adding others
    let setting = |name: &[u8]| settings.get(name)?.last().cloned();
    let encoding = setting(b"/Encoding")?;
    let mut words = encoding.clone().filter(|word| word != b"readonly");
    let is_standard = words.next()? == b"StandardEncoding" && words.next()? == b"def";
    let characters = if is_standard {
        BTreeMap::new()
    } else {
        characters(encoding)?
    };
    // the first glyph is for missing ones, then those with characters have to follow
    let shown: BTreeSet<_> = characters.values().collect();
    glyphs.sort_by_key(|(name, _)| (*name != b".notdef", !shown.contains(name)));
    let (names, glyphs): (Vec<_>, Vec<_>) = glyphs.into_iter().unzip();
    let n_distinct = names.iter().collect::<BTreeSet<_>>().len();
    // CFF has numbers for 65,000 names
    if names.first()? != b".notdef" || n_distinct < names.len() || n_distinct > 64_000 {
        return None;
    }
    let mut strings = Vec::new();
    let mut number_of = |name: &[u8]| {
        let mut standard = STANDARD_NAMES.split(' ').map(str::as_bytes);
        let number = standard.position(|standard| standard == name);
        let number = number.map_or(391 + strings.len(), |idx| idx + 1);
        if number > 390 {
            strings.push(name.to_vec());
        }
        (number as u16).to_be_bytes()
    };
    let mut charset = vec![0];
    let (mut first_codes, mut other_codes) = (Vec::new(), Vec::new());
    for name in &names[1..] {
        let number = number_of(name);
        charset.extend(number);
        let mut codes = characters.iter().filter(|(_, shown)| *shown == name);
        first_codes.extend(codes.next().map(|(code, _)| *code));
        other_codes.extend(codes.map(|(code, _)| [*code, number[0], number[1]]));
    }
    let n_codes = |count: usize| Some([u8::try_from(count).ok()?]);
    let mut encoding = [
        &[0x80][..],
        &n_codes(first_codes.len())?,
        &first_codes,
        &n_codes(other_codes.len())?,
        other_codes.as_flattened(),
    ]
    .concat();
    if is_standard {
        encoding.clear();
    }

    let mut private = Vec::new();
    for (name, operator) in HINTING {
        let numbers = numbers(settings, name)?;
        let mut last = 0.0;
        for number in &numbers {
            // the difference from the last one, without noise from subtracting
            push_setting(&mut private, ((number - last) * 1e9).round() / 1e9)?;
            last = *number;
        }
        private.extend(operator.iter().filter(|_| !numbers.is_empty()));
    }
    let mut top = Vec::new();
    if let Some(mut notice) = setting(b"/Notice") {
        let [high, low] = number_of(notice.next()?.strip_prefix(b"(")?.strip_suffix(b")")?);
        top.extend([28, high, low, 1]);
    }
    for (name, count, operator) in [
        (&b"/FontMatrix"[..], 6, &[12, 7][..]),
        (b"/FontBBox", 4, &[5]),
    ] {
        let numbers = numbers(settings, name)?;
        if numbers.len() != count {
            return None;
        } else if ![&[0.001, 0.0, 0.0, 0.001, 0.0, 0.0][..], &[0.0; 4]].contains(&&numbers[..]) {
            for number in numbers {
                push_setting(&mut top, number)?;
            }
            top.extend(operator);
        }
    }

    let name = setting(b"/FontName")?.name()?.to_vec();
    let mut font = [&[1, 0, 4, 4][..], &index(&[name])].concat();
    let strings = [index(&strings), index(&[])].concat();
    let glyphs = index(&glyphs);
    // positions always take 5 bytes, so with their operators they add 29
    let mut start = font.len() + index(&[vec![0; top.len() + 29]]).len() + strings.len();
    let mut position = |value: usize, operator: &[u8]| {
        top.push(29);
        top.extend((value as u32).to_be_bytes());
        top.extend(operator);
    };
    for (part, operator) in [(&encoding, 16), (&charset, 15), (&glyphs, 17)] {
        // 0 is the standard encoding
        position(if part.is_empty() { 0 } else { start }, &[operator]);
        start += part.len();
    }
    position(private.len(), &[]);
    position(start, &[18]);
    font.extend(index(&[top]));
    font.extend([strings, encoding, charset, glyphs, private].concat());
    Some(font)
}

fn index(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = (items.len() as u16).to_be_bytes().to_vec();
    if !items.is_empty() {
        let mut end = 1_u32;
        out.push(4);
        out.extend(end.to_be_bytes());
        for item in items {
            end += item.len() as u32;
            out.extend(end.to_be_bytes());
        }
        out.extend(items.concat());
    }
    out
}

// Outside of glyphs, numbers with decimals are stored as text with half a byte per character.
fn push_setting(out: &mut Vec<u8>, number: f64) -> Option<()> {
    if number.fract() == 0.0 {
        return push_number(out, (number as Fixed) << 16);
    }
    let digit = |character| match character {
        b'.' => 10,
        b'-' => 14,
        digit => digit - b'0',
    };
    let digits: Vec<_> = number.to_string().bytes().map(digit).chain([15]).collect();
    let pairs = digits.chunks(2);
    out.push(30);
    out.extend(pairs.map(|pair| pair[0] << 4 | pair.get(1).unwrap_or(&15)));
    Some(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // Operators at the position of their number, then those after an escape.
    const OPERATORS: [&str; 2] = [
        "- hstem - vstem vmoveto rlineto hlineto vlineto rrcurveto closepath callsubr return - \
        hsbw endchar - - - hstemhm hintmask cntrmask rmoveto hmoveto vstemhm - - - - - - \
        vhcurveto hvcurveto",
        "dotsection vstem3 - - - - seac - - - - - div - - - callothersubr pop - - - - - - - - - - - \
        - - - - setcurrentpoint - flex",
    ];

    // Glyph code from operators, numbers and masks, which both formats store alike.
    fn assemble(code: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for word in code.split_whitespace() {
            let number = |names: &str| names.split(' ').position(|name| name == word);
            if let Ok(number) = word.parse::<i32>() {
                // Type 1 stores large numbers in its own way
                if number.abs() > 1131 {
                    out.push(255);
                    out.extend(number.to_be_bytes());
                } else {
                    push_number(&mut out, Fixed::from(number) << 16).unwrap();
                }
            } else if let Some(mask) = word.strip_prefix('#') {
                out.push(u8::from_str_radix(mask, 2).unwrap());
            } else if let Some(operator) = number(OPERATORS[0]) {
                out.push(operator as u8);
            } else {
                out.extend([12, number(OPERATORS[1]).expect(word) as u8]);
            }
        }
        out
    }

    fn encrypt(data: &[u8], mut key: u32) -> Vec<u8> {
        let encrypt = |&byte| {
            let cipher = byte ^ (key >> 8) as u8;
            key = ((key + u32::from(cipher)) * 52845 + 22719) & 0xffff;
            cipher
        };
        [b"rand", data].concat().iter().map(encrypt).collect()
    }

    // The first four subroutines are the same in all fonts, for flat curves and changing hints.
    const SUBROUTINES: [&str; 6] = [
        "3 0 callothersubr pop pop setcurrentpoint return",
        "0 1 callothersubr return",
        "0 2 callothersubr return",
        "return",
        "1 3 callothersubr pop callsubr return",
        "400 30 hstem 300 40 vstem return",
    ];
    const A: &str = "50 700 hsbw 0 40 hstem 20 80 vstem 20 0 rmoveto 80 hlineto 300 vlineto \
        -30 40 rlineto -9 41 rlineto -41 hlineto closepath 5 4 callsubr 250 hmoveto \
        301 2 div vlineto 30 20 60 90 hvcurveto 50 60 70 -80 vhcurveto \
        1 callsubr 50 5 rmoveto 2 callsubr -30 -4 rmoveto 2 callsubr 10 -1 rmoveto 2 callsubr \
        20 0 rmoveto 2 callsubr 20 0 rmoveto 2 callsubr 10 0 rmoveto 2 callsubr 20 -9 rmoveto \
        2 callsubr 50 450 951 6 5 div div 0 callsubr -90 -400 -80 20 -70 -60 rrcurveto closepath endchar";
    const B: &str = "0 500 hsbw dotsection 40 40 140 40 240 40 vstem3 40 hmoveto 40 hlineto \
        500 vlineto -40 hlineto 100 hmoveto 40 hlineto 500 vlineto -40 hlineto \
        closepath endchar";

    pub fn contains(font: &[u8], data: &[u8]) -> bool {
        font.windows(data.len()).any(|part| part == data)
    }

    fn font_with(b: &str, copies: &[String]) -> Vec<u8> {
        let entry = |name: &str, code: &str| {
            let code = encrypt(&assemble(code), 4330);
            let start = format!("{name} {} -| ", code.len());
            [start.as_bytes(), &code, b" |-\n"].concat()
        };
        let mut private = b"/Private 9 dict begin /BlueValues [-15 0 700.5 715] def \
            /BlueScale 0.0454545 def /StdHW [40] def /ForceBold false def /Subrs 6 array\n"
            .to_vec();
        for (idx, code) in SUBROUTINES.iter().enumerate() {
            private.extend(entry(&format!("dup {idx}"), code));
        }
        private.extend(b"|- 2 index /CharStrings 4 dict dup begin\n");
        let copies = copies.iter().map(|name| (&name[..], b));
        let glyphs = [("A", A), (".notdef", "0 250 hsbw endchar")].into_iter();
        for (name, code) in glyphs.chain(copies).chain([("odd", b)]) {
            private.extend(entry(&format!("/{name}"), code));
        }
        private.extend(b"end end readonly put noaccess put mark currentfile closefile\n");
        let public = b"%!PS-AdobeFont-1.0: Test\n12 dict begin /FontType 1 def /Notice (By (c) me) def \
            /FontName /Test def \
            /Encoding 256 array 0 1 255 {1 index exch /.notdef put} for dup 65 /odd put dup 65 /A put \
            dup 66 /odd put dup 67 /A put readonly def /PaintType 0 def \
            /FontMatrix [0.001 0 0 0.001 0 0] def /FontBBox {0 -10 700 720} def \
            currentdict end currentfile eexec\n";
        [&public[..], &encrypt(&private, 55665), &[b'0'; 512]].concat()
    }

    /// Shows an A for the codes of A and C, bars for B.
    pub fn type_1_font() -> Vec<u8> {
        font_with(B, &["copy".into()])
    }

    #[test]
    fn only_unused_tables_of_true_type_fonts_are_dropped() {
        let font = |tables: &[(&[u8], &[u8])]| {
            // number of tables, then as powers of 2 and what's left
            let start: &[u8] = match tables.len() {
                3 => b"\0\x01\0\0\0\x03\0\x20\0\x01\0\x10",
                _ => b"\0\x01\0\0\0\x05\0\x40\0\x02\0\x10",
            };
            let (mut entries, mut data) = (start.to_vec(), Vec::new());
            for (name, table) in tables {
                let position = 12 + 16 * tables.len() + data.len();
                entries.extend([*name, b"sums"].concat());
                for number in [position, table.len()] {
                    entries.extend((number as u32).to_be_bytes());
                }
                data.extend(*table);
                data.resize(data.len().next_multiple_of(4), 0);
            }
            [entries, data].concat()
        };
        let [glyf, head, maxp]: [(&[u8], &[u8]); 3] = [
            (b"glyf", b"shapes"),
            (b"head", b"size and sum"),
            (b"maxp", b"3"),
        ];
        let full = font(&[(b"GPOS", &[7; 999]), glyf, head, maxp, (b"name", b"Test")]);
        let mut small = font(&[glyf, head, maxp]);
        let dropped = drop_unused_tables(&full).unwrap();
        assert_eq!(checksum(&dropped), CHECKSUM);
        let sum = 12 + 3 * 16 + 8 + 8; // after 3 entries, glyf and the start of head
        small[sum..sum + 4].copy_from_slice(&dropped[sum..sum + 4]);
        assert_eq!(dropped, small);
        assert_eq!(drop_unused_tables(&small), None);
        for length in 0..full.len() - 8 {
            assert_eq!(drop_unused_tables(&full[..length]), None, "{length}");
        }

        let mut shared = full.clone();
        for entry in shared[12..12 + 4 * 16].as_chunks_mut::<16>().0 {
            entry[8..].copy_from_slice(&[0, 0, 0, 92, 0, 0, 3, 231]); // the first table's 999 bytes
        }
        assert_eq!(drop_unused_tables(&shared), None);
        let mut many = b"\0\x01\0\0\xff\xff\0\0\0\0\0\0".to_vec();
        many.extend(b"name\0\0\0\0\0\0\0\0\0\0\0\0glyf\0\0\0\0\0\0\0\0\0\0\0\0".repeat(40_000));
        assert_eq!(drop_unused_tables(&many), None);

        let mut doc = Document::new();
        let file = doc.add_object(Stream::new(dictionary! { "Length1" => 1 }, full));
        doc.add_object(dictionary! { "FontFile2" => file });
        shrink(&mut doc, &|_, _| {});
        let file = doc.get_object(file).unwrap().as_stream().unwrap();
        assert_eq!(unpack(file).unwrap(), small);
        let len = file.dict.get(b"Length1").unwrap();
        assert_eq!(len, &Object::Integer(small.len() as i64));
    }

    #[test]
    fn glyphs_keep_outlines_and_hints() {
        let font = convert(&type_1_font()).unwrap();
        // the stems of A are at 0, 400 (horizontal), 70 and 350 (vertical)
        let a = [
            assemble("700 0 40 360 30 hstemhm 70 80 200 40 vstemhm hintmask #10100000 70 hmoveto"),
            assemble("80 300 hlineto -30 40 -9 41 rlineto -41 hlineto hintmask #01010000"),
            assemble("250 hmoveto"),
            // 150.5
            vec![255, 0, 150, 128, 0, 7],
            assemble("30 20 60 90 50 60 70 -80 hvcurveto"),
            assemble("20 1 10 -1 20 0 20 0 10 0 20 -9 50 flex"),
            assemble("-90 -400 -80 20 -70 -60 rrcurveto endchar"),
        ];
        let b = "500 40 40 60 40 60 40 vstemhm cntrmask #11100000 40 hmoveto 40 500 -40 hlineto \
            100 hmoveto 40 500 -40 hlineto endchar";
        let [missing, b] = ["250 endchar", b].map(assemble);
        assert!(contains(
            &font,
            &index(&[missing, a.concat(), b.clone(), b])
        ));
        // [-15, 15, 700.5, 14.5], 0.0454545, [40], false
        let hinting = b"\x7c\x9a\x1e\x70\x0a\x5f\x1e\x14\xa5\xff\x06\xb3\x0a\x1e\x0a\x04\x54\x54\x5f\x0c\x09\x8b\x0c\x0e";
        assert!(font.ends_with(hinting), "{:x?}", &font[font.len() - 30..]);
        // codes of 2 glyphs, 1 more code for A, then the names of all: the 34th usual, the
        // first two others
        assert!(contains(
            &font,
            b"\x80\x02AB\x01C\x00\x22\x00\x00\x22\x01\x87\x01\x88"
        ));
        assert!(contains(&font, b"oddcopyBy (c) me"));
    }

    #[test]
    fn unusual_fonts_are_left_alone() {
        let font = type_1_font();
        let converted = convert(&font);
        assert!(converted.is_some());
        let with = |old: &str, new: &str| {
            let mut parts = font.windows(old.len());
            let at = parts.position(|part| part == old.as_bytes());
            let (start, end) = font.split_at(at.unwrap());
            convert(&[start, new.as_bytes(), &end[old.len()..]].concat())
        };
        // comments and text aren't code
        for (old, new) in [
            ("/PaintType 0", "% /PaintType 2 def\n/PaintType 0"),
            (
                "/PaintType 0",
                "/Text (% \\) /PaintType 2 (\\\\)) def /PaintType 0",
            ),
            ("dup 67 /A put", "dup 67 /A put % dup 67 /odd put\r"),
        ] {
            assert_eq!(with(old, new), converted, "{new}");
        }
        let encoding = "256 array 0 1 255 {1 index exch /.notdef put} for";
        for (old, new) in [
            ("/PaintType 0", "/PaintType 2"),
            ("/Notice (By (c) me)", "/WeightVector [1 0]"),
            ("/FontType 1", "/FontBBox [0 0 1 1]"),
            ("/PaintType 0 def", "/Subrs 1 array dup 3 1 -| x |-"),
            ("%!PS", "PS%!"),
            ("dup 65 /A", "dup 6x /A"),
            ("[0.001 0 0", "[0.001 0"),
            (encoding, "StandardEncoding 256 array copy"),
            (encoding, "[/.notdef /A]"),
            (
                encoding,
                &format!("256 array dup 67 /A put {}", &encoding[10..]),
            ),
            (
                "/PaintType 0",
                "/Unused {/Encoding StandardEncoding def} def /PaintType 0",
            ),
            ("255 {1 index", "255 {2 index"),
            ("dup 67 /A put", "dup 67 /A pop"),
            ("dup 67 /A put", "67 /A put"),
        ] {
            assert_eq!(with(old, new), None, "{new}");
        }
        for code in [
            "0 500 hsbw 0 100 0 65 66 seac",
            "0 500 hsbw 40 hlineto",
            "0 500 hsbw 40 hstem endchar",
            "0 500 hsbw 9 callsubr endchar",
            "0 500 hsbw pop endchar",
            "0 500 hsbw 5 0 div endchar",
            "0 32000 1 2 div div hsbw endchar",
        ] {
            assert_eq!(convert(&font_with(code, &[])), None, "{code}");
        }
        // too many steps, bytes, glyphs, glyphs with the same name or stems
        let convert_with = |code: &str, n_copies| {
            let copies: Vec<_> = (0..n_copies).map(|idx| format!("copy{idx}")).collect();
            convert(&font_with(&format!("0 500 hsbw {code}endchar"), &copies))
        };
        assert!(convert_with(&"dotsection ".repeat(9_000), 1_000).is_some());
        assert_eq!(convert_with(&"dotsection ".repeat(9_000), 1_200), None);
        assert_eq!(convert_with(&"dotsection ".repeat(100_000), 0), None);
        assert!(convert_with(&"999 999 rlineto ".repeat(16_000), 0).is_some());
        assert_eq!(convert_with(&"999 999 rlineto ".repeat(17_000), 0), None);
        // too large, also when added up
        for (moves, count) in [
            ("2147483647 1 32767 div 2 div div hmoveto ", 2),
            ("2147483647 hmoveto ", 49_000),
        ] {
            let code = moves.repeat(count) + "1 hlineto ";
            assert_eq!(convert_with(&code, 0), None, "{moves}");
        }
        assert_eq!(convert_with("", 64_000), None);
        assert_eq!(convert(&font_with(B, &["A".into()])), None);
        let lines = "1 2 rlineto ".repeat(25) + "closepath 5 hlineto ";
        let stems: Vec<_> = (0..24).map(|idx| format!("{idx} 1 hstem ")).collect();
        let font_with_lines = convert_with(&(stems[1..].concat() + &lines), 0).unwrap();
        let end = assemble("1 2 rlineto 1 2 rlineto 0 hmoveto 5 hlineto endchar");
        assert!(contains(&font_with_lines, &end));
        assert_eq!(convert_with(&(stems.concat() + &lines), 0), None);
        for length in 0..font.len() - 600 {
            assert_eq!(convert(&font[..length]), None, "{length}");
        }
    }
}
