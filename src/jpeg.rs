//! Lossless repacking of JPEGs (ITU-T T.81). Reads the numbers a baseline JPEG stores and writes
//! the same ones as a progressive JPEG, whose passes compress better.

use std::hash::{DefaultHasher, Hash, Hasher};

use rayon::prelude::*;

use crate::images::decode_jpeg;

/// Frequencies of 8x8 pixels in zigzag order, coarse to fine.
type Block = [i16; 64];

/// Largest image to repack, limits memory to 0.5 GB.
const MAX_BLOCKS: usize = 1 << 22;

struct Component {
    id: u8,
    /// Blocks per unit of an interleaved scan.
    across: usize,
    down: usize,
    /// Blocks that show part of the image. Interleaved scans store a few more.
    width: usize,
    height: usize,
    /// Stored blocks per row.
    stride: usize,
    blocks: Vec<Block>,
}

struct Frame {
    /// Header segments to copy: metadata and quantization tables.
    kept: Vec<u8>,
    /// Content of the segment with the image size and components.
    header: Vec<u8>,
    units: (usize, usize),
    components: Vec<Component>,
}

/// The same image in fewer bytes. None if the JPEG isn't baseline, is damaged or wouldn't shrink.
pub fn repack(jpeg: &[u8]) -> Option<Vec<u8>> {
    let frame = read(jpeg)?;
    let channels = frame.components.len();
    // comparing hashes needs less memory than keeping both decoded images
    let hash = |jpeg| {
        let mut hasher = DefaultHasher::new();
        decode_jpeg(jpeg, channels)?.data.hash(&mut hasher);
        Some(hasher.finish())
    };
    // drops the frame when done, since decoding the result needs memory, too
    let pack = move || write(&frame);
    let (packed, before) = rayon::join(pack, || hash(jpeg));
    let is_same = packed.len() < jpeg.len() && hash(&packed)? == before?;
    is_same.then_some(packed)
}

impl Frame {
    // Unit, component and block number of every block in a scan, in the order they are stored.
    fn order(&self, scan: &[usize]) -> impl Iterator<Item = (usize, usize, usize)> {
        let is_interleaved = scan.len() > 1;
        let (units_wide, units_high) = match scan {
            [only] => (self.components[*only].width, self.components[*only].height),
            _ => self.units,
        };
        (0..units_wide * units_high).flat_map(move |unit| {
            let (row, col) = (unit / units_wide, unit % units_wide);
            scan.iter().flat_map(move |&idx| {
                let part = &self.components[idx];
                let (across, down) = if is_interleaved {
                    (part.across, part.down)
                } else {
                    (1, 1)
                };
                (0..across * down).map(move |nth| {
                    let (x, y) = (col * across + nth % across, row * down + nth / across);
                    (unit, idx, y * part.stride + x)
                })
            })
        })
    }
}

// === Reading ===

/// Code length and symbol for any next 16 bits. Length 0 marks invalid codes.
type Lookup = Vec<(u8, u8)>;

fn read(jpeg: &[u8]) -> Option<Frame> {
    let mut rest = jpeg.strip_prefix(&[0xff, 0xd8])?;
    let (mut kept, mut frame) = (Vec::new(), None::<Frame>);
    let mut tables: [Option<Lookup>; 8] = Default::default();
    let mut restart_interval = 0;
    let mut n_scanned = 0;
    loop {
        let kind = *rest.strip_prefix(&[0xff])?.first()?;
        if kind == 0xff {
            rest = &rest[1..]; // padding
            continue;
        }
        if kind == 0xd9 {
            let mut frame = frame?;
            frame.kept = kept;
            return (n_scanned == frame.components.len()).then_some(frame);
        }
        let length = usize::from(u16::from_be_bytes([*rest.get(2)?, *rest.get(3)?]));
        let (segment, after) = rest.split_at_checked(2 + length)?;
        let content = segment.get(4..)?;
        rest = after;
        match kind {
            0xc0 | 0xc1 if frame.is_none() => frame = Some(read_header(content)?),
            0xc4 => read_tables(content, &mut tables)?,
            0xdd => restart_interval = usize::from(u16::from_be_bytes(content.try_into().ok()?)),
            0xda => {
                let frame = frame.as_mut()?;
                let mut bits = BitReader::new(rest);
                n_scanned += read_scan(content, frame, &tables, restart_interval, &mut bits)?;
                rest = bits.finish()?;
            }
            // tables that change between scans would need to stay in place
            0xdb if n_scanned > 0 => return None,
            0xdb | 0xe0..=0xef | 0xfe => kept.extend(segment),
            _ => return None,
        }
    }
}

fn read_header(content: &[u8]) -> Option<Frame> {
    let &[8, h1, h2, w1, w2, count, ref parts @ ..] = content else {
        return None;
    };
    let height = usize::from(u16::from_be_bytes([h1, h2]));
    let width = usize::from(u16::from_be_bytes([w1, w2]));
    let parts = parts.as_chunks::<3>().0;
    let factors = |part: &[u8; 3]| (usize::from(part[1] >> 4), usize::from(part[1] & 15));
    let is_valid = matches!(count, 1 | 3 | 4)
        && content.len() == 6 + 3 * usize::from(count)
        && width * height > 0
        && parts.iter().all(|part| {
            let (across, down) = factors(part);
            (1..=4).contains(&across) && (1..=4).contains(&down)
        });
    if !is_valid {
        return None;
    }
    let max_across = parts.iter().map(|part| factors(part).0).max()?;
    let max_down = parts.iter().map(|part| factors(part).1).max()?;
    let units = (
        width.div_ceil(8 * max_across),
        height.div_ceil(8 * max_down),
    );
    let blocks_per_unit: usize = parts
        .iter()
        .map(|part| factors(part).0 * factors(part).1)
        .sum();
    // the first scan written has all components, which may have 10 blocks per unit
    if units.0 * units.1 * blocks_per_unit > MAX_BLOCKS || (count > 1 && blocks_per_unit > 10) {
        return None;
    }
    let component = |part: &[u8; 3]| {
        let (across, down) = factors(part);
        let stride = units.0 * across;
        Component {
            id: part[0],
            across,
            down,
            width: (width * across).div_ceil(8 * max_across),
            height: (height * down).div_ceil(8 * max_down),
            stride,
            blocks: vec![[0; 64]; stride * units.1 * down],
        }
    };
    Some(Frame {
        kept: Vec::new(),
        header: content.to_vec(),
        units,
        components: parts.iter().map(component).collect(),
    })
}

fn read_tables(mut content: &[u8], tables: &mut [Option<Lookup>; 8]) -> Option<()> {
    while let Some((&slot, rest)) = content.split_first() {
        let (counts, rest) = rest.split_at_checked(16)?;
        let n_symbols = counts.iter().map(|&count| usize::from(count)).sum();
        let (mut symbols, rest) = rest.split_at_checked(n_symbols)?;
        let mut lookup = Vec::with_capacity(1 << 16);
        for (&count, length) in counts.iter().zip(1..) {
            let (these, others) = symbols.split_at(usize::from(count));
            let n_entries = 1 << (16 - length);
            if lookup.len() + these.len() * n_entries > 1 << 16 {
                return None; // more codes than 16 bits have room for
            }
            for &symbol in these {
                lookup.resize(lookup.len() + n_entries, (length, symbol));
            }
            symbols = others;
        }
        if slot & 0b1110_1100 != 0 {
            return None;
        }
        lookup.resize(1 << 16, (0, 0));
        tables[usize::from(slot >> 4 << 2 | slot & 3)] = Some(lookup);
        content = rest;
    }
    Some(())
}

struct BitReader<'a> {
    data: &'a [u8],
    bits: u64,
    n_bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            bits: 0,
            n_bits: 0,
        }
    }

    // The next 16 bits, zeros after the end.
    fn peek(&mut self) -> usize {
        while self.n_bits < 16 {
            let byte = match *self.data {
                [0xff, 0, ref rest @ ..] => {
                    self.data = rest;
                    0xff
                }
                [byte, ref rest @ ..] if byte != 0xff => {
                    self.data = rest;
                    byte
                }
                _ => return (self.bits << (16 - self.n_bits) & 0xffff) as usize,
            };
            self.bits = self.bits << 8 | u64::from(byte);
            self.n_bits += 8;
        }
        (self.bits >> (self.n_bits - 16) & 0xffff) as usize
    }

    fn symbol(&mut self, table: &Lookup) -> Option<u8> {
        let (length, symbol) = table[self.peek()];
        self.n_bits = self.n_bits.checked_sub(u32::from(length))?;
        (length > 0).then_some(symbol)
    }

    // A signed number of `size` bits. Negative ones start with a 0 bit and are one too large.
    fn number(&mut self, size: u8) -> Option<i32> {
        if size == 0 {
            return Some(0);
        }
        let value = (self.peek() >> (16 - size)) as i32;
        self.n_bits = self.n_bits.checked_sub(u32::from(size))?;
        let is_negative = value >> (size - 1) == 0;
        Some(value - if is_negative { (1 << size) - 1 } else { 0 })
    }

    // What follows the scan. None if part of it is left, a sign of damage.
    fn finish(mut self) -> Option<&'a [u8]> {
        self.peek();
        (self.n_bits < 8).then_some(self.data)
    }
}

// Returns how many components the scan has.
fn read_scan(
    content: &[u8],
    frame: &mut Frame,
    tables: &[Option<Lookup>; 8],
    restart_interval: usize,
    bits: &mut BitReader,
) -> Option<usize> {
    let (&count, parts) = content.split_first()?;
    let (parts, [0, 63, 0]) = parts.split_at_checked(2 * usize::from(count))? else {
        return None;
    };
    let (mut scan, mut coders) = (Vec::new(), Vec::new());
    for &[id, slots] in parts.as_chunks::<2>().0 {
        let idx = frame.components.iter().position(|part| part.id == id)?;
        // also refuses components stored twice
        let is_new = !scan.contains(&idx)
            && frame.components[idx]
                .blocks
                .iter()
                .all(|block| *block == [0; 64]);
        if !is_new || slots & 0b1100_1100 != 0 {
            return None;
        }
        scan.push(idx);
        let coarse = tables[usize::from(slots >> 4)].as_ref()?;
        let fine = tables[usize::from(4 | slots & 3)].as_ref()?;
        coders.push((idx, coarse, fine));
    }
    if scan.is_empty() {
        return None;
    }
    let mut last = [0; 4];
    let mut done = 0;
    let order: Vec<_> = frame.order(&scan).collect();
    for (unit, idx, block) in order {
        if unit != done {
            done = unit;
            if restart_interval > 0 && unit % restart_interval == 0 {
                let rest = std::mem::replace(bits, BitReader::new(&[])).finish()?;
                let number = (unit / restart_interval - 1) % 8;
                let rest = rest.strip_prefix(&[0xff, 0xd0 + number as u8])?;
                *bits = BitReader::new(rest);
                last = [0; 4];
            }
        }
        let (_, coarse, fine) = coders.iter().find(|coder| coder.0 == idx)?;
        let block = &mut frame.components[idx].blocks[block];
        let size = bits.symbol(coarse).filter(|&size| size < 16)?;
        last[idx] += bits.number(size)?;
        // 8-bit pixels need far less, more would overflow when writing differences
        if last[idx].abs() > 1 << 13 {
            return None;
        }
        block[0] = last[idx] as i16;
        let mut position = 1;
        while position < 64 {
            let symbol = bits.symbol(fine)?;
            let (zeros, size) = (usize::from(symbol >> 4), symbol & 15);
            position += zeros;
            if size > 0 {
                *block.get_mut(position)? = bits.number(size)?.try_into().ok()?;
            } else if zeros == 0 {
                break;
            } else if zeros != 15 {
                return None;
            }
            position += 1;
        }
    }
    Some(scan.len())
}

// === Writing ===

/// Takes a code table, a symbol to code with it, if any, and up to 16 plain bits and their number.
trait Emit: FnMut(u8, Option<u8>, u16, u8) {}
impl<T: FnMut(u8, Option<u8>, u16, u8)> Emit for T {}

// The scans libjpeg uses: first coarse values without their last bits, then the missing bits.
fn write(frame: &Frame) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8];
    out.extend(&frame.kept);
    segment(&mut out, 0xc2, &frame.header);

    let all: Vec<_> = (0..frame.components.len()).collect();
    let each = |range, bits| all.iter().map(move |&idx| (vec![idx], range, bits));
    let mut scans = vec![(all.clone(), [0, 0], [0, 1])];
    scans.extend(each([1, 5], [0, 2]));
    scans.extend(each([6, 63], [0, 2]));
    scans.extend(each([1, 63], [2, 1]));
    scans.push((all.clone(), [0, 0], [1, 0]));
    scans.extend(each([1, 63], [1, 0]));
    let scans = scans.par_iter();
    let scans = scans.map(|(scan, range, bits)| write_scan(frame, scan, *range, *bits));
    for scan in scans.collect::<Vec<_>>() {
        out.extend(scan);
    }
    out.extend([0xff, 0xd9]);
    out
}

fn segment(out: &mut Vec<u8>, kind: u8, content: &[u8]) {
    out.extend([0xff, kind]);
    out.extend((content.len() as u16 + 2).to_be_bytes());
    out.extend(content);
}

fn size_of(value: u16) -> u8 {
    (16 - value.leading_zeros()) as u8
}

// Average brightness or color of each block, as differences between neighbors.
fn coarse(frame: &Frame, scan: &[usize], low: u8, emit: &mut impl Emit) {
    let mut last = [0; 4];
    for (_, idx, block) in frame.order(scan) {
        let value = i32::from(frame.components[idx].blocks[block][0]) >> low;
        let difference = value - std::mem::replace(&mut last[idx], value);
        let size = size_of(difference.unsigned_abs() as u16);
        // negative numbers are stored one smaller, their highest bit is then 0
        let bits = (difference - i32::from(difference < 0)) as u16 & ((1 << size) - 1);
        emit(u8::from(idx > 0), Some(size), bits, size);
    }
}

/// Codes one scan of details, merging the ends of consecutive blocks.
struct DetailCoder<'a, E> {
    emit: &'a mut E,
    /// Blocks in a row with nothing left to code, and the last bits of values in them.
    n_ended: u16,
    ended_bits: Vec<bool>,
}

impl<E: Emit> DetailCoder<'_, E> {
    fn push(&mut self, symbol: Option<u8>, bits: u16, n_bits: u8) {
        (self.emit)(0, symbol, bits, n_bits);
    }

    fn push_all(&mut self, bits: &mut Vec<bool>) {
        for bit in bits.drain(..) {
            self.push(None, u16::from(bit), 1);
        }
    }

    fn end_blocks(&mut self) {
        if self.n_ended > 0 {
            let size = size_of(self.n_ended) - 1;
            self.push(Some(size << 4), self.n_ended & ((1 << size) - 1), size);
            self.n_ended = 0;
            let mut bits = std::mem::take(&mut self.ended_bits);
            self.push_all(&mut bits);
        }
    }
}

// Details of one component without their last `low` bits. If `is_known`, all but one of the
// other bits were already written.
fn fine(
    frame: &Frame,
    idx: usize,
    [first, last]: [u8; 2],
    is_known: bool,
    low: u8,
    emit: &mut impl Emit,
) {
    let mut coder = DetailCoder {
        emit,
        n_ended: 0,
        ended_bits: Vec::new(),
    };
    for (_, _, block) in frame.order(&[idx]) {
        let block = &frame.components[idx].blocks[block][usize::from(first)..=usize::from(last)];
        let size = |value: &i16| value.unsigned_abs() >> low;
        let is_new = |value: &i16| size(value) > 0 && !(is_known && size(value) > 1);
        let last_new = block.iter().rposition(is_new);
        let (mut zeros, mut known_bits) = (0, Vec::new());
        for (position, value) in block.iter().enumerate() {
            if size(value) == 0 {
                zeros += 1;
                continue;
            }
            while zeros > 15 && Some(position) <= last_new {
                coder.end_blocks();
                coder.push(Some(0xf0), 0, 0);
                coder.push_all(&mut known_bits);
                zeros -= 16;
            }
            if !is_new(value) {
                known_bits.push(size(value) & 1 == 1);
                continue;
            }
            coder.end_blocks();
            let n_bits = size_of(size(value));
            let bits = if *value < 0 {
                !size(value)
            } else {
                size(value)
            };
            coder.push(
                Some(zeros << 4 | n_bits),
                bits & ((1 << n_bits) - 1),
                n_bits,
            );
            coder.push_all(&mut known_bits);
            zeros = 0;
        }
        if zeros > 0 || !known_bits.is_empty() {
            coder.n_ended += 1;
            coder.ended_bits.append(&mut known_bits);
            if coder.n_ended == 0x7fff {
                coder.end_blocks();
            }
        }
    }
    coder.end_blocks();
}

// What one scan stores. All but one of the bits above `high` were already written.
fn code(frame: &Frame, scan: &[usize], range: [u8; 2], [high, low]: [u8; 2], emit: &mut impl Emit) {
    if range != [0, 0] {
        fine(frame, scan[0], range, high > 0, low, emit);
    } else if high == 0 {
        coarse(frame, scan, low, emit);
    } else {
        for (_, idx, block) in frame.order(scan) {
            let last_bit = frame.components[idx].blocks[block][0] as u16 & 1;
            emit(0, None, last_bit, 1);
        }
    }
}

// Goes through the blocks twice, to count symbols and then to write them, since a list of them
// can take several times the memory of the image.
fn write_scan(frame: &Frame, scan: &[usize], range: [u8; 2], bits: [u8; 2]) -> Vec<u8> {
    let ([first, last], [high, low]) = (range, bits);
    let mut out = Vec::new();
    let mut counts = [[0_u32; 256]; 2];
    code(
        frame,
        scan,
        range,
        bits,
        &mut |table, symbol: Option<u8>, _, _| {
            if let Some(symbol) = symbol {
                counts[usize::from(table)][usize::from(symbol)] += 1;
            }
        },
    );
    let mut codes = [[(0_u16, 0_u8); 256]; 2];
    for (slot, counts) in counts.iter().enumerate() {
        if counts.iter().all(|&count| count == 0) {
            continue;
        }
        let (n_codes, symbols) = huffman(counts);
        let mut symbols_left = symbols.iter();
        let mut code = 0;
        for (&count, length) in n_codes.iter().zip(1..) {
            for &symbol in symbols_left.by_ref().take(usize::from(count)) {
                codes[slot][usize::from(symbol)] = (code, length);
                code += 1;
            }
            code <<= 1;
        }
        let slot = u8::from(first > 0) << 4 | slot as u8;
        segment(&mut out, 0xc4, &[&[slot], &n_codes[..], &symbols].concat());
    }
    let mut header = vec![scan.len() as u8];
    for &idx in scan {
        let table = u8::from(first == 0 && idx > 0);
        header.extend([frame.components[idx].id, table << 4]);
    }
    header.extend([first, last, high << 4 | low]);
    segment(&mut out, 0xda, &header);

    let (mut buffer, mut n_buffered) = (0_u64, 0);
    let mut push = |value: u16, size: u8| {
        buffer = buffer << size | u64::from(value);
        n_buffered += size;
        while n_buffered >= 8 {
            n_buffered -= 8;
            let byte = (buffer >> n_buffered) as u8;
            out.push(byte);
            if byte == 0xff {
                out.push(0); // tells data from markers
            }
        }
    };
    code(
        frame,
        scan,
        range,
        bits,
        &mut |table, symbol: Option<u8>, bits, n_bits| {
            if let Some(symbol) = symbol {
                let (code, length) = codes[usize::from(table)][usize::from(symbol)];
                push(code, length);
            }
            push(bits, n_bits);
        },
    );
    push(0x7f, 7); // completes the last byte, the rest is dropped
    out
}

// The best code for symbols that occur this often: how many have each length from 1 to 16 bits,
// and the symbols from shortest to longest (Annex K.2 of the standard).
fn huffman(counts: &[u32; 256]) -> ([u8; 16], Vec<u8>) {
    // the extra symbol ends up with the code of all ones, which isn't allowed
    let mut groups: Vec<(u64, Vec<usize>)> = counts
        .iter()
        .enumerate()
        .filter(|&(_, &count)| count > 0)
        .map(|(symbol, &count)| (u64::from(count) << 9, vec![symbol]))
        .chain([(1, vec![256])])
        .collect();
    let mut lengths = [0_usize; 257];
    while groups.len() > 1 {
        groups.sort_by_key(|group| std::cmp::Reverse(group.0));
        let (Some(first), Some(mut second)) = (groups.pop(), groups.pop()) else {
            unreachable!("there are at least two groups");
        };
        second.0 += first.0;
        second.1.extend(first.1);
        for &symbol in &second.1 {
            lengths[symbol] += 1;
        }
        groups.push(second);
    }
    let mut n_codes = [0_u8; 64];
    for &length in lengths.iter().filter(|&&length| length > 0) {
        n_codes[length] += 1;
    }
    // shorten codes of more than 16 bits, at the cost of a shorter one
    for length in (17..64).rev() {
        while n_codes[length] > 0 {
            let shorter = (1..length - 1).rev().find(|&length| n_codes[length] > 0);
            let shorter = shorter.expect("a full code has shorter ones to split");
            n_codes[length] -= 2;
            n_codes[length - 1] += 1;
            n_codes[shorter + 1] += 2;
            n_codes[shorter] -= 1;
        }
    }
    let longest = n_codes.iter().rposition(|&count| count > 0);
    n_codes[longest.expect("there is at least one code")] -= 1; // the extra symbol's
    let mut symbols: Vec<u8> = (0..=255)
        .filter(|&symbol| counts[usize::from(symbol)] > 0)
        .collect();
    symbols.sort_by_key(|&symbol| lengths[usize::from(symbol)]);
    let n_codes = std::array::from_fn(|idx| n_codes[idx + 1]);
    (n_codes, symbols)
}

#[cfg(test)]
mod tests {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};

    use super::*;

    fn n_channels(kind: ColorType) -> usize {
        match kind {
            ColorType::Luma => 1,
            ColorType::Rgb => 3,
            _ => 4,
        }
    }

    // A baseline JPEG of `color`, or of a smooth and a busy half without one.
    fn baseline(
        shape: [u16; 2],
        kind: ColorType,
        sampling: SamplingFactor,
        color: Option<u8>,
    ) -> Vec<u8> {
        let channels = n_channels(kind);
        let mut noise = 1_u32;
        let size = usize::from(shape[0]) * usize::from(shape[1]) * channels;
        let pixels = (0..size).map(|idx| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let value = (idx / channels % usize::from(shape[0]) * 3 + idx % channels * 40) as u8;
            let noise = if idx > size / 2 {
                (noise >> 26) as u8
            } else {
                0
            };
            color.unwrap_or(value ^ noise)
        });
        let pixels: Vec<_> = pixels.collect();
        let mut jpeg = Vec::new();
        let mut encoder = Encoder::new(&mut jpeg, 90);
        encoder.set_sampling_factor(sampling);
        encoder.set_restart_interval(if shape[0] % 2 == 1 { 3 } else { 0 });
        encoder
            .add_app_segment(9, b"kept metadata".to_vec())
            .unwrap();
        encoder.encode(&pixels, shape[0], shape[1], kind).unwrap();
        jpeg
    }

    #[test]
    fn repacked_jpegs_keep_pixels_and_metadata() {
        use ColorType::{CmykAsYcck, Luma, Rgb};
        use SamplingFactor::{F_1_1, F_2_1, F_2_2, F_4_1};
        for (shape, kind, sampling, color) in [
            ([160, 120], Luma, F_1_1, None),
            ([161, 123], Luma, F_1_1, None),
            ([160, 120], Rgb, F_1_1, None),
            ([161, 123], Rgb, F_1_1, None),
            ([161, 123], Rgb, F_2_1, None),
            ([161, 123], Rgb, F_2_2, None),
            ([161, 123], Rgb, F_4_1, None),
            ([161, 123], CmykAsYcck, F_1_1, None),
            ([161, 123], CmykAsYcck, F_2_2, None),
            // more empty blocks in a row than one symbol can count
            ([1600, 1600], Luma, F_1_1, Some(77)),
        ] {
            let jpeg = baseline(shape, kind, sampling, color);
            let case = format!("{shape:?} {kind:?} {sampling:?}");
            let packed = repack(&jpeg).expect(&case);
            assert!(
                packed.len() * 100 < jpeg.len() * 97,
                "{case}: {} -> {}",
                jpeg.len(),
                packed.len()
            );
            let channels = n_channels(kind);
            let [before, after] = [&jpeg, &packed].map(|jpeg| decode_jpeg(jpeg, channels).unwrap());
            assert!(before.data == after.data, "{case}");
            assert!(
                packed.windows(13).any(|part| part == b"kept metadata"),
                "{case}"
            );
            // it's progressive now
            assert_eq!(repack(&packed), None, "{case}");
        }
    }

    #[test]
    fn damaged_jpegs_are_left_alone() {
        let jpeg = baseline([64, 64], ColorType::Rgb, SamplingFactor::F_1_1, None);
        assert!(repack(&jpeg).is_some());
        let scan = jpeg
            .windows(2)
            .position(|part| part == [0xff, 0xda])
            .unwrap();
        let without =
            |range: std::ops::Range<usize>| [&jpeg[..range.start], &jpeg[range.end..]].concat();
        let mut twice = jpeg.clone();
        twice.truncate(jpeg.len() - 2);
        twice.extend(&jpeg[scan..]);
        for (case, damaged) in [
            ("empty", vec![]),
            ("cut off", jpeg[..jpeg.len() / 2].to_vec()),
            ("no end", jpeg[..jpeg.len() - 2].to_vec()),
            ("missing data", without(jpeg.len() - 60..jpeg.len() - 2)),
            (
                "extra data",
                [&jpeg[..jpeg.len() - 2], &[1; 9], &[0xff, 0xd9]].concat(),
            ),
            ("no scan", without(scan..jpeg.len() - 2)),
            ("no header", without(2..scan)),
            ("two scans of the same", twice),
        ] {
            assert!(read(&damaged).is_none(), "{case}");
        }
    }

    #[test]
    fn huffman_codes_are_short_and_valid() {
        let mut fibonacci = [0; 256];
        let (mut one, mut two) = (1_u32, 1_u32);
        for count in &mut fibonacci[..40] {
            *count = one;
            (one, two) = (two, one + two);
        }
        let mut only = [0; 256];
        only[7] = 5;
        let mut few = [0; 256];
        few[..4].copy_from_slice(&[100, 1, 10, 30]);
        for (counts, expected) in [
            (fibonacci, None),
            ([1; 256], None),
            (only, Some((vec![1], vec![7]))),
            (few, Some((vec![1, 1, 1, 1], vec![0, 3, 2, 1]))),
        ] {
            let (n_codes, symbols) = huffman(&counts);
            let n_used = counts.iter().filter(|&&count| count > 0).count();
            assert_eq!(symbols.len(), n_used);
            assert_eq!(
                n_codes.iter().map(|&n| usize::from(n)).sum::<usize>(),
                n_used
            );
            assert!(
                symbols
                    .windows(2)
                    .all(|pair| counts[usize::from(pair[0])] >= counts[usize::from(pair[1])])
            );
            // room for exactly one more code of at most 16 bits, the forbidden all ones
            let taken: u32 = n_codes
                .iter()
                .zip(1..)
                .map(|(&n, length)| u32::from(n) << (16 - length))
                .sum();
            assert!(taken < 1 << 16, "{taken}");
            if let Some((expected_codes, expected_symbols)) = expected {
                assert_eq!(n_codes[..expected_codes.len()], expected_codes);
                assert_eq!(symbols, expected_symbols);
            }
        }
    }
}
