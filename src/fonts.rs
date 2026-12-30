//! Converts Type 1 fonts, which LaTeX embeds, to CFF. Both store the same outlines and hints, but
//! Type 1 encrypts them, which keeps them from being compressed.
//!
//! Follows Adobe's "Type 1 Font Format" and technical notes 5176 (CFF) and 5177 (Type 2
//! charstrings). Fonts with anything unusual stay as they are.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use lopdf::{Document, Object, Stream, dictionary};

use crate::pdf::{Progress, deflate, map_streams, unpack};

/// Replace Type 1 fonts that are smaller as CFF.
pub fn shrink(doc: &mut Document, progress: Progress) {
    let file = |object: &Object| {
        object
            .as_dict()
            .ok()?
            .get(b"FontFile")
            .ok()?
            .as_reference()
            .ok()
    };
    let files: BTreeSet<_> = doc.objects.values().filter_map(file).collect();
    let is_font = |stream: &Stream| stream.dict.has(b"Length1");
    let smaller = map_streams(doc, "repacking fonts", progress, is_font, |id, stream| {
        let font = files.contains(&id).then(|| unpack(stream))??;
        let data = deflate(&convert(&font)?);
        (data.len() < stream.content.len()).then_some((id, data))
    });
    let smaller: HashMap<_, _> = smaller
        .into_iter()
        .map(|(id, data)| {
            let dict = dictionary! { "Subtype" => "Type1C", "Filter" => "FlateDecode" };
            (id, doc.add_object(Stream::new(dict, data)))
        })
        .collect();
    for object in doc.objects.values_mut() {
        if let Some(new) = file(object).and_then(|id| smaller.get(&id))
            && let Ok(descriptor) = object.as_dict_mut()
        {
            descriptor.remove(b"FontFile");
            descriptor.set("FontFile3", *new);
        }
    }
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
            _ => {
                self.0[1..]
                    .iter()
                    .position(is_end)
                    .unwrap_or(self.0.len() - 1)
                    + 1
            }
        };
        self.0.split_off(..len)
    }
}

// Text in parentheses may contain more of them, unpaired ones after a backslash.
fn text_len(text: &[u8]) -> Option<usize> {
    let (mut depth, mut is_escaped) = (0, false);
    let end = text.iter().position(|byte| {
        if !is_escaped {
            depth += i32::from(*byte == b'(') - i32::from(*byte == b')');
        }
        is_escaped = *byte == b'\\' && !is_escaped;
        depth == 0
    });
    Some(end? + 1)
}

impl<'a> Tokens<'a> {
    fn number<T: std::str::FromStr>(&mut self) -> Option<T> {
        str::from_utf8(self.next()?).ok()?.parse().ok()
    }

    // None unless exactly these words follow.
    fn expect(&mut self, words: &str) -> Option<()> {
        let mut words = words.split(' ').map(str::as_bytes);
        words.all(|word| self.next() == Some(word)).then_some(())
    }

    // The numbers in brackets.
    fn numbers(&mut self) -> Option<Vec<f64>> {
        self.next().filter(|token| b"[{".contains(&token[0]))?;
        let mut numbers = Vec::new();
        while !matches!(self.clone().next()?, b"]" | b"}") {
            numbers.push(self.number().filter(|number: &f64| number.is_finite())?);
        }
        Some(numbers)
    }

    // Binary data after its length and an operator that reads it.
    fn binary(&mut self) -> Option<&'a [u8]> {
        let length = self.number()?;
        self.next()?;
        let (data, rest) = self.0.get(1..)?.split_at_checked(length)?;
        self.0 = rest;
        Some(data)
    }
}

/// What follows each name. None if it is defined more than once, so that code picks one.
type Settings<'a> = HashMap<&'a [u8], Option<Tokens<'a>>>;

fn note<'a>(settings: &mut Settings<'a>, name: &'a [u8], value: &Tokens<'a>) {
    let is_new = settings.insert(name, Some(value.clone())).is_none();
    // some programs change the encoding by adding another
    if !is_new && name != b"/Encoding" {
        settings.insert(name, None);
    }
}

fn decrypt(data: &[u8], mut key: u16) -> Vec<u8> {
    let decrypt = |&byte: &u8| {
        let plain = byte ^ (key >> 8) as u8;
        key = key
            .wrapping_add(byte.into())
            .wrapping_mul(52845)
            .wrapping_add(22719);
        plain
    };
    data.iter().map(decrypt).collect()
}

fn convert(font: &[u8]) -> Option<Vec<u8>> {
    let start = b"currentfile eexec";
    let split = font.windows(start.len()).position(|part| part == start)?;
    let (public, encrypted) = (&font[..split], &font[split + start.len()..]);
    let mut settings = Settings::new();
    let mut tokens = Tokens(public.strip_prefix(b"%!").map(|_| public)?);
    while let Some(token) = tokens.next() {
        if token[0] == b'/' {
            note(&mut settings, token, &tokens);
        }
    }

    let private = decrypt(encrypted.trim_ascii_start(), 55665);
    let mut tokens = Tokens(private.get(4..)?);
    let (mut subroutines, mut glyphs) = (None, None::<Vec<_>>);
    // a font that ends before its glyphs do is cut off
    loop {
        let token = tokens.next()?;
        if let Some(glyphs) = &mut glyphs {
            if token == b"end" {
                break;
            } else if token[0] == b'/' {
                glyphs.push((&token[1..], tokens.binary()?));
            }
        } else if token == b"/CharStrings" {
            glyphs = Some(Vec::new());
        } else if token == b"/Subrs" {
            if subroutines.replace(HashMap::new()).is_some() {
                return None;
            }
        } else if token[0] == b'/' {
            note(&mut settings, token, &tokens);
        } else if let Some(subroutines) = &mut subroutines
            && token == b"dup"
        {
            subroutines.insert(tokens.number::<i64>()?, tokens.binary()?);
        }
    }

    // fonts with several masters are blended by code
    let paint = settings.get(&b"/PaintType"[..]).cloned();
    let is_filled = paint.is_none_or(|paint| paint.and_then(|mut paint| paint.number()) == Some(0));
    if settings.contains_key(&b"/WeightVector"[..]) || !is_filled {
        return None;
    }
    let n_random = match settings.get(&b"/lenIV"[..]) {
        Some(value) => value.clone()?.number()?,
        None => 4,
    };
    let decrypt = |data: &[u8]| match usize::try_from(n_random) {
        Ok(n_random) => decrypt(data, 4330).get(n_random..).map(<[u8]>::to_vec),
        Err(_) => (n_random == -1).then(|| data.to_vec()),
    };
    let subroutines = subroutines.unwrap_or_default().into_iter();
    let subroutines = subroutines.map(|(idx, code)| Some((idx, decrypt(code)?)));
    let subroutines = subroutines.collect::<Option<_>>()?;
    let glyphs = glyphs?.into_iter().map(|(name, code)| {
        let mut glyph = Glyph {
            parts: vec![Part::default()],
            ..Default::default()
        };
        let is_complete = glyph.run(&decrypt(code)?, &subroutines, 0)?;
        Some((name, is_complete.then(|| glyph.finish())??))
    });
    write(&settings, glyphs.collect::<Option<_>>()?)
}

// === Glyphs ===

/// Numbers in glyphs have 16 binary decimals.
type Fixed = i64;

/// A straight part of a glyph that should cover whole pixels: whether it's vertical, its position
/// and thickness.
type Stem = (bool, Fixed, Fixed);

/// Drawing operators with their arguments and the hints that apply to them.
#[derive(Clone, Default)]
struct Part {
    stems: BTreeSet<Stem>,
    operators: Vec<(u8, Vec<Fixed>)>,
}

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
    flex: Option<Vec<[Fixed; 2]>>,
    /// Three stems with equal gaps, as in an m.
    even_stems: BTreeSet<Stem>,
    parts: Vec<Part>,
    n_steps: usize,
}

/// Subroutines that call others many times could take forever. Real glyphs need far less.
const MAX_STEPS: usize = 100_000;
/// Most arguments a CFF operator may have.
const MAX_ARGS: usize = 48;

impl Glyph {
    /// Execute Type 1 code. Returns whether that finished the glyph.
    fn run(
        &mut self,
        mut code: &[u8],
        subroutines: &HashMap<i64, Vec<u8>>,
        depth: usize,
    ) -> Option<bool> {
        while let Some((&byte, rest)) = code.split_first() {
            code = rest;
            self.n_steps += 1;
            if self.n_steps > MAX_STEPS {
                return None;
            }
            let mut next = || code.split_off_first().copied().map(i64::from);
            let number = match byte {
                32..=246 => i64::from(byte) - 139,
                247..=250 => (i64::from(byte) - 247) * 256 + next()? + 108,
                251..=254 => (251 - i64::from(byte)) * 256 - next()? - 108,
                255 => i32::from_be_bytes(*code.split_off(..4)?.as_array()?).into(),
                11 => return Some(false),
                10 => {
                    let code = subroutines.get(&(self.stack.pop()? >> 16))?;
                    if depth == 10 {
                        return None;
                    }
                    if self.run(code, subroutines, depth + 1)? {
                        return Some(true);
                    }
                    continue;
                }
                14 => return Some(true),
                12 => {
                    self.run_escaped(*code.split_off_first()?)?;
                    continue;
                }
                _ => {
                    self.draw(byte)?;
                    continue;
                }
            };
            self.stack.push(number << 16);
        }
        Some(false)
    }

    fn run_escaped(&mut self, byte: u8) -> Option<()> {
        match byte {
            // a ÷ b, rounded
            12 => {
                let (divisor, number) = (self.stack.pop()?, self.stack.pop()?);
                let ratio = (number as f64 / divisor as f64 * 65536.0).round();
                self.stack
                    .push(ratio.is_finite().then_some(ratio as Fixed)?);
            }
            16 => {
                let (code, count) = (self.stack.pop()? >> 16, self.stack.pop()? >> 16);
                let first = self.stack.len().checked_sub(count.try_into().ok()?)?;
                let args = self.stack.split_off(first);
                self.run_postscript(code, &args)?;
            }
            17 => self.stack.push(self.results.pop()?),
            // three stems
            1 | 2 => {
                let stack = std::mem::take(&mut self.stack);
                let (stems, []) = stack.as_chunks::<2>() else {
                    return None;
                };
                for stem in stems {
                    let stem = self.add_stem(byte == 1, *stem);
                    self.even_stems.insert(stem);
                }
            }
            // marks dots, has no effect. The other sets the point where flex ends anyway
            0 | 33 => self.stack.clear(),
            _ => return None,
        }
        Some(())
    }

    fn run_postscript(&mut self, code: i64, args: &[Fixed]) -> Option<()> {
        match (code, args) {
            (0, &[size, x, y]) => {
                let [first, second, others @ ..] = &self.flex.take()?[..] else {
                    return None;
                };
                let start = [first[0] + second[0], first[1] + second[1]];
                let points = [&[start], others].concat();
                let args = [points.as_flattened(), &[size]].concat();
                (args.len() == 13).then(|| self.push(FLEX, &args))?;
                self.results = vec![y, x];
            }
            (1, []) => self.flex = Some(Vec::new()),
            (2, []) => {}
            // different hints from here on, set by a subroutine
            (3, &[subroutine]) => {
                self.parts.push(Part::default());
                self.results = vec![subroutine];
            }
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
            (1 | 3, &[start, size]) => {
                self.add_stem(operator == 3, [start, size]);
            }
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
            points.push([x, y]);
        } else {
            self.offset = [self.offset[0] + x, self.offset[1] + y];
            self.is_drawing = false;
        }
    }

    fn part(&mut self) -> &mut Part {
        self.parts.last_mut().expect("starts with one part")
    }

    fn add_stem(&mut self, is_vertical: bool, [start, size]: [Fixed; 2]) -> Stem {
        let start = start + if is_vertical { self.margin } else { 0 };
        if !self.part().operators.is_empty() {
            let stems = self.part().stems.clone();
            self.parts.push(Part {
                stems,
                operators: Vec::new(),
            });
        }
        self.part().stems.insert((is_vertical, start, size));
        (is_vertical, start, size)
    }

    // Add an operator that draws, which has the same number in both formats.
    fn push(&mut self, operator: u8, args: &[Fixed]) {
        if !self.is_drawing {
            let move_by = match std::mem::take(&mut self.offset) {
                [x, 0] => (22, vec![x]),
                [0, y] => (4, vec![y]),
                offset => (21, offset.to_vec()),
            };
            self.part().operators.push(move_by);
            self.is_drawing = true;
        }
        // CFF can draw several lines or curves at once
        let operators = &mut self.part().operators;
        if let Some((last, last_args)) = operators.last_mut()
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
        operators.push((operator, args.to_vec()));
    }

    /// The glyph as CFF stores it.
    fn finish(mut self) -> Option<Vec<u8>> {
        self.parts.retain(|part| !part.operators.is_empty());
        let mut stems = self.even_stems.clone();
        stems.extend(self.parts.iter().flat_map(|part| &part.stems));
        let has_changes = self.parts.iter().any(|part| part.stems != stems);
        let is_masked = has_changes || !self.even_stems.is_empty();
        let mask = |wanted: &BTreeSet<Stem>| -> Vec<u8> {
            let is_wanted: Vec<_> = stems.iter().map(|stem| wanted.contains(stem)).collect();
            let byte = |bits: &[bool]| {
                let bits = bits.iter().enumerate();
                bits.fold(0, |byte, (idx, &bit)| byte | u8::from(bit) << (7 - idx))
            };
            is_wanted.chunks(8).map(byte).collect()
        };

        let mut out = Vec::new();
        push_number(&mut out, self.width)?;
        for (is_vertical, plain, masked) in [(false, 1, 18), (true, 3, 23)] {
            let stems = stems.iter().filter(|stem| stem.0 == is_vertical);
            let (mut end, mut count) = (0, 0);
            for &(_, start, size) in stems {
                push_number(&mut out, start - end)?;
                push_number(&mut out, size)?;
                end = start + size;
                count += 1;
            }
            // the width is an argument, too
            if 1 + 2 * count > MAX_ARGS {
                return None;
            }
            if count > 0 {
                out.push(if is_masked { masked } else { plain });
            }
        }
        if !self.even_stems.is_empty() {
            out.push(20);
            out.extend(mask(&self.even_stems));
        }
        let mut last_stems = None;
        for part in &self.parts {
            if has_changes && last_stems != Some(&part.stems) {
                out.push(19);
                out.extend(mask(&part.stems));
                last_stems = Some(&part.stems);
            }
            for (operator, args) in &part.operators {
                for &arg in args {
                    push_number(&mut out, arg)?;
                }
                if *operator == FLEX {
                    out.push(12);
                }
                out.push(*operator);
            }
        }
        out.push(14);
        Some(out)
    }
}

/// Second byte of the operator, the only one with two.
const FLEX: u8 = 35;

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

/// Hinting settings, their operators and whether they store differences between numbers.
const HINTING: [(&[u8], &[u8], bool); 13] = [
    (b"/BlueValues", &[6], true),
    (b"/OtherBlues", &[7], true),
    (b"/FamilyBlues", &[8], true),
    (b"/FamilyOtherBlues", &[9], true),
    (b"/StdHW", &[10], true),
    (b"/StdVW", &[11], true),
    (b"/BlueScale", &[12, 9], false),
    (b"/BlueShift", &[12, 10], false),
    (b"/BlueFuzz", &[12, 11], false),
    (b"/StemSnapH", &[12, 12], true),
    (b"/StemSnapV", &[12, 13], true),
    (b"/LanguageGroup", &[12, 17], false),
    (b"/ExpansionFactor", &[12, 18], false),
];

fn hinting(settings: &Settings) -> Option<Vec<u8>> {
    let mut private = Vec::new();
    for (key, operator, is_list) in HINTING {
        let Some(value) = settings.get(key).cloned() else {
            continue;
        };
        let mut last = 0.0;
        let numbers = if is_list {
            value?.numbers()?
        } else {
            vec![value?.number()?]
        };
        for number in &numbers {
            // without noise from subtracting
            push_setting(&mut private, ((number - last) * 1e9).round() / 1e9)?;
            last = *number;
        }
        if !numbers.is_empty() {
            private.extend(operator);
        }
    }
    if let Some(value) = settings.get(&b"/ForceBold"[..]).cloned() {
        private.extend([139 + u8::from(value?.next()? == b"true"), 12, 14]);
    }
    Some(private)
}

type Codes<'a> = BTreeMap<&'a [u8], Vec<u8>>;

// Which characters show each glyph unless the PDF says so. None if any other code is involved.
fn codes(mut encoding: Tokens<'_>) -> Option<Codes<'_>> {
    encoding.expect("256 array")?;
    let mut names = BTreeMap::new();
    loop {
        match encoding.next()? {
            b"def" => break,
            b"readonly" => {}
            b"0" => encoding.expect("1 255 { 1 index exch /.notdef put } for")?,
            b"dup" => {
                let code: u8 = encoding.number()?;
                names.insert(code, encoding.next()?.strip_prefix(b"/")?);
                encoding.expect("put")?;
            }
            _ => return None,
        }
    }
    let mut codes = Codes::new();
    for (code, name) in names {
        codes.entry(name).or_default().push(code);
    }
    Some(codes)
}

fn write(settings: &Settings, mut glyphs: Vec<(&[u8], Vec<u8>)>) -> Option<Vec<u8>> {
    let setting = |key: &[u8]| settings.get(key).cloned();
    let encoding = setting(b"/Encoding")??;
    let mut words = encoding.clone().filter(|word| word != b"readonly");
    let is_standard = words.next()? == b"StandardEncoding" && words.next()? == b"def";
    let codes = if is_standard {
        Codes::new()
    } else {
        codes(encoding)?
    };
    // the first glyph is for missing ones, then those with codes have to follow
    glyphs.sort_by_key(|(name, _)| (*name != b".notdef", !codes.contains_key(name)));
    let names: Vec<_> = glyphs.iter().map(|(name, _)| *name).collect();
    let n_distinct = names.iter().collect::<BTreeSet<_>>().len();
    // CFF has numbers for 65,000 names
    if names.first() != Some(&&b".notdef"[..]) || n_distinct < names.len() || n_distinct > 64_000 {
        return None;
    }
    let mut strings = Vec::new();
    let mut number_of = |name: &[u8]| -> [u8; 2] {
        let standard = STANDARD_NAMES
            .split(' ')
            .position(|known| known.as_bytes() == name);
        let number = standard.map_or(391 + strings.len(), |idx| idx + 1);
        if standard.is_none() {
            strings.push(name.to_vec());
        }
        (number as u16).to_be_bytes()
    };
    let mut charset = vec![0];
    let mut first_codes = Vec::new();
    let mut other_codes = Vec::new();
    for name in &names[1..] {
        let number = number_of(name);
        charset.extend(number);
        if let Some([first, others @ ..]) = codes.get(name).map(Vec::as_slice) {
            first_codes.push(*first);
            other_codes.extend(others.iter().map(|&code| [code, number[0], number[1]]));
        }
    }
    let mut encoding = vec![0x80, u8::try_from(first_codes.len()).ok()?];
    encoding.extend(first_codes);
    encoding.push(u8::try_from(other_codes.len()).ok()?);
    encoding.extend(other_codes.as_flattened());
    if is_standard {
        encoding.clear();
    }

    let private = hinting(settings)?;
    let mut top = Vec::new();
    if let Some(notice) = setting(b"/Notice") {
        let [high, low] = number_of(notice?.next()?.strip_prefix(b"(")?.strip_suffix(b")")?);
        top.extend([28, high, low, 1]);
    }
    let matrix = setting(b"/FontMatrix")??.numbers()?;
    let bounds = setting(b"/FontBBox")??.numbers()?;
    if matrix.len() != 6 || bounds.len() != 4 {
        return None;
    }
    for (numbers, operator, usual) in [
        (
            matrix,
            &[12, 7][..],
            &[0.001, 0.0, 0.0, 0.001, 0.0, 0.0][..],
        ),
        (bounds, &[5], &[0.0; 4]),
    ] {
        if numbers != usual {
            for number in numbers {
                push_setting(&mut top, number)?;
            }
            top.extend(operator);
        }
    }

    let name = setting(b"/FontName")??.next()?.strip_prefix(b"/")?.to_vec();
    let mut font = [&[1, 0, 4, 4][..], &index(&[name])].concat();
    let end = [index(&strings), index(&[])].concat();
    let glyphs: Vec<_> = glyphs.into_iter().map(|(_, code)| code).collect();
    let glyphs = index(&glyphs);
    // positions always take 5 bytes, so with their operators they add 29
    let start = font.len() + index(&[vec![0; top.len() + 29]]).len() + end.len();
    let mut position = |value: usize, operator: &[u8]| {
        top.push(29);
        top.extend((value as u32).to_be_bytes());
        top.extend(operator);
    };
    let after_encoding = start + encoding.len();
    let after_charset = after_encoding + charset.len();
    position(if is_standard { 0 } else { start }, &[16]);
    position(after_encoding, &[15]);
    position(after_charset, &[17]);
    position(private.len(), &[]);
    position(after_charset + glyphs.len(), &[18]);
    font.extend(index(&[top]));
    for part in [end, encoding, charset, glyphs, private] {
        font.extend(part);
    }
    Some(font)
}

fn index(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = (items.len() as u16).to_be_bytes().to_vec();
    if items.is_empty() {
        return out;
    }
    out.push(4);
    let mut end = 1_u32;
    out.extend(end.to_be_bytes());
    for item in items {
        end += item.len() as u32;
        out.extend(end.to_be_bytes());
    }
    out.extend(items.concat());
    out
}

// Outside of glyphs, numbers with decimals are stored as text with half a byte per character.
fn push_setting(out: &mut Vec<u8>, number: f64) -> Option<()> {
    if number.fract() == 0.0 {
        return push_number(out, (number as Fixed) << 16);
    }
    let digit = |character| match character {
        '.' => 10,
        '-' => 14,
        digit => digit as u8 - b'0',
    };
    let mut digits: Vec<_> = number.to_string().chars().map(digit).collect();
    digits.push(15);
    if digits.len() % 2 == 1 {
        digits.push(15);
    }
    out.push(30);
    out.extend(
        digits
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[high, low]| high << 4 | low),
    );
    Some(())
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // Glyph code from operators and numbers, which both formats store alike.
    fn assemble(code: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for word in code.split_whitespace() {
            if let Ok(number) = word.parse::<Fixed>() {
                push_number(&mut out, number << 16).unwrap();
                continue;
            }
            let operator: &[u8] = match word {
                "hstem" => &[1],
                "vstem" => &[3],
                "vmoveto" => &[4],
                "rlineto" => &[5],
                "hlineto" => &[6],
                "vlineto" => &[7],
                "rrcurveto" => &[8],
                "closepath" => &[9],
                "callsubr" => &[10],
                "return" => &[11],
                "hsbw" => &[13],
                "endchar" => &[14],
                "hstemhm" => &[18],
                "hintmask" => &[19],
                "cntrmask" => &[20],
                "rmoveto" => &[21],
                "hmoveto" => &[22],
                "vstemhm" => &[23],
                "vhcurveto" => &[30],
                "hvcurveto" => &[31],
                "dotsection" => &[12, 0],
                "vstem3" => &[12, 1],
                "seac" => &[12, 6],
                "div" => &[12, 12],
                "callothersubr" => &[12, 16],
                "pop" => &[12, 17],
                "setcurrentpoint" => &[12, 33],
                "flex" => &[12, FLEX],
                mask => &[u8::from_str_radix(mask.strip_prefix('#').unwrap(), 2).unwrap()],
            };
            out.extend(operator);
        }
        out
    }

    fn encrypt(data: &[u8], mut key: u16) -> Vec<u8> {
        let encrypt = |&byte: &u8| {
            let cipher = byte ^ (key >> 8) as u8;
            key = key
                .wrapping_add(cipher.into())
                .wrapping_mul(52845)
                .wrapping_add(22719);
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

    fn font_with(b: &str) -> Vec<u8> {
        let mut private = b"dup /Private 9 dict dup begin /BlueValues [-15 0 700.5 715] def \
            /BlueScale 0.0454545 def /StdHW [40] def /ForceBold false def /Subrs 6 array\n"
            .to_vec();
        for (idx, code) in SUBROUTINES.iter().enumerate() {
            let code = encrypt(&assemble(code), 4330);
            private.extend(format!("dup {idx} {} -| ", code.len()).bytes());
            private.extend(code);
            private.extend(b" |\n");
        }
        private.extend(b"|- 2 index /CharStrings 4 dict dup begin\n");
        for (name, code) in [
            ("A", A),
            (".notdef", "0 250 hsbw endchar"),
            ("Z", "0 260 hsbw endchar"),
            ("odd", b),
        ] {
            let code = encrypt(&assemble(code), 4330);
            private.extend(format!("/{name} {} -| ", code.len()).bytes());
            private.extend(code);
            private.extend(b" |-\n");
        }
        private.extend(b"end end readonly put noaccess put mark currentfile closefile\n");
        let public = b"%!PS-AdobeFont-1.0: Test\n12 dict begin /FontType 1 def /Notice (By (c) me) def /FontName /Test def \
            /Encoding 256 array 0 1 255 {1 index exch /.notdef put} for dup 65 /odd put dup 65 /A put \
            dup 66 /odd put dup 67 /A put readonly def /PaintType 0 def \
            /FontMatrix [0.001 0 0 0.001 0 0] def /FontBBox {0 -10 700 720} def \
            currentdict end currentfile eexec\n";
        [&public[..], &encrypt(&private, 55665), &[b'0'; 512]].concat()
    }

    /// Shows an A for the codes of A and C, bars for B.
    pub fn type_1_font() -> Vec<u8> {
        font_with(B)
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
        // the last one has no code
        let z = assemble("260 endchar");
        let glyphs = [assemble("250 endchar"), a.concat(), assemble(b), z];
        let glyphs = index(&glyphs);
        assert!(font.windows(glyphs.len()).any(|part| part == glyphs));
        // [-15, 15, 700.5, 14.5], 0.0454545, [40], false
        let hinting = b"\x7c\x9a\x1e\x70\x0a\x5f\x1e\x14\xa5\xff\x06\xb3\x0a\x1e\x0a\x04\x54\x54\x5f\x0c\x09\x8b\x0c\x0e";
        assert!(font.ends_with(hinting), "{:x?}", &font[font.len() - 30..]);
        // codes of 2 glyphs, 1 more code for A, then the names of all: the 34th usual, the
        // first other and the 59th usual one
        let codes = b"\x80\x02AB\x01C\x00\x22\x00\x00\x22\x01\x87\x00\x3b";
        assert!(font.windows(codes.len()).any(|part| part == codes));
        assert!(font.windows(9).any(|part| part == b"By (c) me"));
    }

    #[test]
    fn comments_and_text_are_not_code() {
        let font = type_1_font();
        let with = |old: &str, new: &str| {
            let at = font
                .windows(old.len())
                .position(|part| part == old.as_bytes());
            let (start, end) = font.split_at(at.unwrap());
            convert(&[start, new.as_bytes(), &end[old.len()..]].concat())
        };
        let paint = "/PaintType 0 def";
        assert!(convert(&font).is_some());
        for new in [
            "% /PaintType 2 def\n/PaintType 0 def",
            "/Text (% \\) /PaintType 2 (\\\\)) def /PaintType 0 def",
        ] {
            assert_eq!(with(paint, new), convert(&font), "{new}");
        }
        let commented = "dup 67 /A put % dup 67 /odd put\r";
        assert_eq!(with("dup 67 /A put", commented), convert(&font));
    }

    #[test]
    fn fonts_with_too_many_glyphs_are_left_alone() {
        let mut settings = Settings::new();
        let mut tokens = Tokens(
            b"/Encoding StandardEncoding readonly def /FontMatrix [0.001 0 0 0.001 0 0] def \
            /FontBBox [0 0 1 1] def /FontName /Test def",
        );
        while let Some(token) = tokens.next() {
            note(&mut settings, token, &tokens);
        }
        let names: Vec<_> = (1..=64_000).map(|idx| format!("g{idx}")).collect();
        let names = names.iter().map(String::as_bytes);
        let glyphs: Vec<_> = std::iter::once(&b".notdef"[..])
            .chain(names)
            .map(|name| (name, vec![14]))
            .collect();
        assert!(write(&settings, glyphs[..64_000].to_vec()).is_some());
        assert_eq!(write(&settings, glyphs), None);
    }

    #[test]
    fn unusual_fonts_are_left_alone() {
        let font = type_1_font();
        assert!(convert(&font).is_some());
        for (old, new) in [
            ("/PaintType 0", "/PaintType 2"),
            ("/Notice (By (c) me)", "/WeightVector [1 0]"),
            ("/FontName /Test", "/FontBBox [0 0 1 1]"),
            ("%!PS", "PS%!"),
            ("dup 65 /A", "dup 6x /A"),
            ("[0.001 0 0", "[0.001 0"),
            (
                "256 array 0 1 255 {1 index exch /.notdef put} for",
                "StandardEncoding 256 array copy",
            ),
            (
                "256 array 0 1 255 {1 index exch /.notdef put} for",
                "[/.notdef /A]",
            ),
            ("255 {1 index", "255 {2 index"),
            ("dup 67 /A put", "dup 67 /A pop"),
            ("dup 67 /A put", "67 /A put"),
        ] {
            let at = font
                .windows(old.len())
                .position(|part| part == old.as_bytes())
                .unwrap();
            let changed = [&font[..at], new.as_bytes(), &font[at + old.len()..]].concat();
            assert_eq!(convert(&changed), None, "{new}");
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
            assert_eq!(convert(&font_with(code)), None, "{code}");
        }
        let with_steps = |count| format!("0 500 hsbw {}endchar", "dotsection ".repeat(count));
        assert!(convert(&font_with(&with_steps(9_000))).is_some());
        assert_eq!(convert(&font_with(&with_steps(100_000))), None);
        for length in 0..font.len() - 600 {
            assert_eq!(convert(&font[..length]), None, "{length}");
        }
    }
}
