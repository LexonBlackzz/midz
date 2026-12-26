//! Fast blocks: long repeats are cut out (any length, any distance), the events left are sorted by what their bytes
//! mean, and LZMA2 packs all that.
//!
//! An .xz stream of: a byte (how keys are written), a varint for the size of each part, then the parts (see `Parts` and
//! FORMAT.md).
use crate::{next_event, varlen, Res, Tick, Unit};
use liblzma::stream::{Check, Filters, LzmaOptions, Stream, PRESET_EXTREME};
use std::io::Read;

const MIN: usize = 64; // shorter repeats are left to LZMA2
const BITS: u32 = 20;
const WAYS: usize = 64;

// What is in `Parts`, in this order.
const RUNS: usize = 0; // varints: literal bytes before each match
const LENS: usize = 1; // varints: match lengths
const DISTS: usize = 2; // 4 bytes each, highest first: 0..2 = same distance as the last / 2nd / 3rd last different one, else distance + 2
const DELTAS: usize = 3; // of each event, as they were
const KINDS: usize = 4; // of each event: its status byte, or if it had none, the upper half of the one that goes on. Or `RAW`
const KEYS: usize = 5; // first data byte (see `DIFF`)
const VELS: usize = 6; // second data byte, of note-ons,
const OFFS: usize = 7; // of note-offs,
const CTLS: usize = 8; // and of anything else
const REST: usize = 9; // SysEx and meta events from behind the status byte on, and for `RAW` a varint and as many bytes
const PARTS: usize = 10;
const RAW: u8 = 0;

// How keys are written, whatever makes the block smallest:
const DIFF: u8 = 0; // each less the one before
const PLAIN: u8 = 1; // as they are
const PAIRS: u8 = 2; // as they are, but each behind its kind in `KINDS`

#[derive(Default)]
struct Parts { p: [Vec<u8>; PARTS] }
impl Parts {
    fn raw(&mut self, b: &[u8]) {
        if b.is_empty() { return }
        self.p[KINDS].push(RAW);
        put(&mut self.p[REST], b.len());
        self.p[REST].extend_from_slice(b);
    }
    /// One event, whose status byte is `st`, there or not.
    fn event(&mut self, b: &[u8], st: u8) {
        let i = b.iter().position(|x| *x < 128).map_or(b.len(), |i| i + 1);
        let given = b.get(i).is_some_and(|x| *x >= 128);
        let data = &b[(i + given as usize).min(b.len())..];
        let whole = match st { 0xf0.. => given, 0xc0..=0xdf => data.len() == 1, 0x80.. => data.len() == 2, _ => false };
        if !whole { return self.raw(b) }
        self.p[DELTAS].extend_from_slice(&b[..i]);
        self.p[KINDS].push(if given { st } else { st >> 4 });
        if st >= 0xf0 { return self.p[REST].extend_from_slice(data) }
        self.p[KEYS].push(data[0]);
        if let Some(v) = data.get(1) { self.p[vels(st >> 4)].push(*v) }
    }
}
/// All parts, with the keys written in the way that seems best, and which that is.
fn finish(mut o: Parts) -> Res<(u8, Vec<u8>)> {
    let mut last = 0;
    let diff: Vec<u8> = o.p[KEYS].iter().map(|k| k.wrapping_sub(std::mem::replace(&mut last, *k))).collect();
    let mut keys = o.p[KEYS].iter();
    let mut pairs = Vec::with_capacity(o.p[KEYS].len() * 2);
    for &k in &o.p[KINDS] {
        pairs.push(k);
        if k != RAW && k < 0xf0 { pairs.extend(keys.next()) }
    }
    // (a quick try tells enough)
    let size = |b: &[u8]| -> Res<usize> { Ok(xz(b, b.len(), 1, 1)?.len()) };
    let kinds = size(&o.p[KINDS])?;
    let sizes = [kinds + size(&diff)?, kinds + size(&o.p[KEYS])?, size(&pairs)?];
    let how = (0..3).min_by_key(|i| sizes[*i]).unwrap() as u8;
    match how {
        DIFF => o.p[KEYS] = diff,
        PAIRS => (o.p[KINDS], o.p[KEYS]) = (pairs, vec![]),
        _ => {}
    }
    let mut all = vec![how];
    for v in &o.p { put(&mut all, v.len()) }
    for v in &o.p { all.extend_from_slice(v) }
    Ok((how, all))
}
fn vels(kind: u8) -> usize {
    match kind { 9 => VELS, 8 => OFFS, _ => CTLS }
}

pub fn put(o: &mut Vec<u8>, mut v: usize) {
    while v > 127 {
        o.push(v as u8 | 128);
        v >>= 7;
    }
    o.push(v as u8);
}
pub fn get(b: &mut &[u8]) -> Res<usize> {
    let mut v = 0u64;
    for i in 0..5 {
        let (&x, rest) = b.split_first().ok_or("corrupt archive")?;
        *b = rest;
        v |= (x as u64 & 127) << (7 * i);
        if x < 128 { return Ok(v as usize) }
    }
    Err("corrupt archive".into())
}
/// What is in an .xz stream, unless that is more than `most` bytes, or takes more than `memory` to unpack.
pub fn unxz(b: &[u8], most: u64, memory: u64) -> Res<Vec<u8>> {
    let mut all = vec![];
    let xz = Stream::new_stream_decoder(memory, 0)?;
    liblzma::bufread::XzDecoder::new_stream(b, xz).take(most + 1).read_to_end(&mut all)?;
    if all.len() as u64 > most { return Err("too much in an .xz stream".into()) }
    Ok(all)
}
/// `r`, about `len` bytes, as an .xz stream. `pos` = 1 if every other byte is alike.
pub fn xz(r: impl Read, len: usize, preset: u32, pos: u32) -> Res<Vec<u8>> {
    let mut o = LzmaOptions::new_preset(preset)?;
    o.dict_size((len as u32).clamp(1 << 16, 1 << 30)); // no bigger than useful: the decoder allocates it
    // (these bytes hardly depend on the one before)
    o.literal_context_bits(1).position_bits(pos);
    let xz = Stream::new_stream_encoder(Filters::new().lzma2(&o), Check::Crc32)?;
    let mut out = vec![];
    liblzma::read::XzEncoder::new_stream(r, xz).read_to_end(&mut out)?;
    Ok(out)
}

/// The last places each 24-byte string was seen at the start of an event.
struct Table(Vec<[u32; WAYS]>);
impl Table {
    fn at(&mut self, b: &[u8], p: usize) -> Option<&mut [u32; WAYS]> {
        let mut a = 0u64;
        for w in b.get(p..p + 24)?.chunks_exact(8) {
            a = (a ^ u64::from_le_bytes(w.try_into().unwrap())).wrapping_mul(0x9E3779B97F4A7C15);
            a ^= a >> 29;
        }
        Some(&mut self.0[(a.wrapping_mul(0xD6E8FEB86659FD93) >> (64 - BITS)) as usize])
    }
    fn add(&mut self, b: &[u8], p: usize) {
        if let Some(e) = self.at(b, p) {
            if e[0] == p as u32 + 1 { return } // where a match ended, p may be in already
            e.copy_within(0..WAYS - 1, 1);
            e[0] = p as u32 + 1;
        }
    }
}
/// The longest match, with a small preference for a distance used just before: length, distance, which of those.
fn longest(table: &mut Table, raw: &[u8], p: usize, end: usize, reps: &[usize; 3]) -> (usize, usize, usize) {
    let (mut len, mut dist, mut src) = (0, 0, 3);
    for (i, &r) in reps.iter().enumerate() {
        if r == 0 || r > p { continue }
        let l = same(raw, p - r, p, end);
        if l > len { (len, dist, src) = (l, r, i) }
    }
    if let Some(e) = table.at(raw, p) {
        for &q in e.iter().filter(|&&q| q > 0 && q as usize <= p) {
            let q = q as usize - 1;
            let l = same(raw, q, p, end);
            if l > len + 16 * (src < 3) as usize { (len, dist, src) = (l, p - q, 3) }
        }
    }
    (len, dist, src)
}
fn same(b: &[u8], q: usize, p: usize, end: usize) -> usize {
    let mut l = 0;
    while p + l + 8 <= end && b[q + l..q + l + 8] == b[p + l..p + l + 8] { l += 8 }
    while p + l < end && b[q + l] == b[p + l] { l += 1 }
    l
}

/// Tells `tick` how far the packing is, as LZMA2 takes in what it is given.
struct Watched<'a> { left: &'a [u8], all: usize, raw: usize, told: u64, tick: Tick<'a> }
impl Read for Watched<'_> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        let n = self.left.read(b)?;
        let now = ((self.all - self.left.len()) as u128 * self.raw as u128 / self.all as u128) as u64;
        (self.tick)(now - self.told);
        self.told = now;
        Ok(n)
    }
}

pub fn pack(raw: &[u8], units: &[Unit], tick: Tick) -> Res<Vec<u8>> {
    let mut o = Parts::default();
    let mut table = Table(vec![[0; WAYS]; 1 << BITS]);
    let mut reps = [0usize; 3];
    let (mut p, mut lit) = (0, 0); // lit = where the literals since the last match start
    let mut unit_end = 0;
    for u in units {
        unit_end += u.len;
        let track = u.cont || raw[p..unit_end].starts_with(b"MTrk");
        let head = if !track { unit_end } else if u.cont { p } else { (p + 8).min(unit_end) };
        o.raw(&raw[p..head]);
        p = head;
        let mut st = 0u8;
        while p < unit_end {
            let (mut len, dist, src) = longest(&mut table, raw, p, unit_end, &reps);
            table.add(raw, p);
            // whole events only
            if (MIN..4096).contains(&len) {
                // is there a better one an event later?
                if let Some(q) = next_event(&raw[..unit_end], p, &mut { st }) {
                    let next = longest(&mut table, raw, q, unit_end, &reps);
                    if next.0 > len + 4 { len = 0 }
                }
            }
            let (start, limit, mut s) = (p, p + len, st);
            if len >= MIN {
                while let Some(q) = next_event(&raw[..limit], p, &mut { s }) {
                    next_event(&raw[..limit], p, &mut s);
                    p = q;
                    // ponytail: only the start of a long match is indexed; its source already is
                    if p < limit && p - start < 4096 { table.add(raw, p) }
                }
            }
            if p - start >= MIN {
                put(&mut o.p[RUNS], start - lit);
                put(&mut o.p[LENS], p - start - MIN);
                o.p[DISTS].extend((if src < 3 { src } else { dist + 2 } as u32).to_be_bytes());
                (lit, st) = (p, s);
                reps.copy_within(0..src.min(2), 1);
                reps[0] = dist;
            } else {
                let next = next_event(&raw[..unit_end], start, &mut st);
                p = next.unwrap_or(unit_end);
                if next.is_some() { o.event(&raw[start..p], st) } else { o.raw(&raw[start..p]) }
            }
        }
    }
    let (how, all) = finish(o)?;
    xz(Watched { left: &all, all: all.len(), raw: raw.len(), told: 0, tick }, all.len(), 9 | PRESET_EXTREME, (how == PAIRS) as u32)
}

/// The parts, as they are used up.
struct Left<'a> { p: [&'a [u8]; PARTS], how: u8, key: u8 }
impl<'a> Left<'a> {
    #[inline(always)]
    fn byte(&mut self, part: usize) -> Res<u8> {
        let (&x, rest) = self.p[part].split_first().ok_or(BAD)?;
        self.p[part] = rest;
        Ok(x)
    }
    fn bytes(&mut self, part: usize, n: usize) -> Res<&'a [u8]> {
        let (x, rest) = self.p[part].split_at_checked(n).ok_or(BAD)?;
        self.p[part] = rest;
        Ok(x)
    }
    /// Events that are `n` bytes in all.
    fn literals(&mut self, out: &mut Vec<u8>, n: usize) -> Res<()> {
        let end = out.len() + n;
        while out.len() < end {
            let kind = self.byte(KINDS)?;
            if kind == RAW {
                let n = get(&mut self.p[REST])?;
                if n > end - out.len() { return Err(BAD.into()) }
                out.extend_from_slice(self.bytes(REST, n)?);
                continue;
            }
            loop {
                let x = self.byte(DELTAS)?;
                out.push(x);
                if x < 128 { break }
            }
            if kind >= 128 { out.push(kind) }
            if kind >= 0xf0 {
                let n = varlen(self.p[REST], (kind == 0xff) as usize).and_then(|(l, p)| p.checked_add(l)).ok_or(BAD)?;
                if n > end.saturating_sub(out.len()) { return Err(BAD.into()) }
                out.extend_from_slice(self.bytes(REST, n)?);
                continue;
            }
            let key = self.byte(if self.how == PAIRS { KINDS } else { KEYS })?;
            self.key = if self.how == DIFF { self.key.wrapping_add(key) } else { key };
            out.push(self.key);
            let kind = if kind >= 128 { kind >> 4 } else { kind };
            if !matches!(kind, 0xc | 0xd) { out.push(self.byte(vels(kind))?) }
        }
        if out.len() == end { Ok(()) } else { Err(BAD.into()) }
    }
}
const BAD: &str = "corrupt block";

/// `out`: a used buffer, to be filled again.
pub fn unpack(comp: &[u8], len: usize, mut out: Vec<u8>) -> Res<Vec<u8>> {
    // (every byte of the parts makes one, but for those of `RAW` ones and matches: they make more than half as many)
    let most = len as u64 * 2 + 1024;
    let all = unxz(comp, most, most * 3 / 2 + (1 << 20))?;
    let (&how, mut b) = all.split_first().ok_or(BAD)?;
    if !matches!(how, DIFF | PLAIN | PAIRS) { return Err(BAD.into()) }
    let mut sizes = [0; PARTS];
    for n in &mut sizes { *n = get(&mut b)? }
    let mut left = Left { p: [&[]; PARTS], how, key: 0 };
    for (p, n) in left.p.iter_mut().zip(sizes) { (*p, b) = b.split_at_checked(n).ok_or(BAD)? }
    out.clear();
    out.reserve_exact(len + 16); // (events may go over the end before that is noticed)
    let mut reps = [0usize; 3];
    while !left.p[RUNS].is_empty() {
        let n = get(&mut left.p[RUNS])?;
        let mut l = get(&mut left.p[LENS])? + MIN;
        let d = u32::from_be_bytes(left.bytes(DISTS, 4)?.try_into()?) as usize;
        if out.len() + n + l > len { return Err(BAD.into()) }
        left.literals(&mut out, n)?;
        let dist = if d < 3 { reps[d] } else { d - 2 };
        reps.copy_within(0..d.min(2), 1);
        reps[0] = dist;
        if dist == 0 || dist > out.len() { return Err(BAD.into()) }
        // a match may overlap itself: what is copied doubles each round
        let from = out.len() - dist;
        while l > 0 {
            let n = l.min(out.len() - from);
            out.extend_from_within(from..from + n);
            l -= n;
        }
    }
    let n = len - out.len();
    left.literals(&mut out, n)?;
    Ok(out)
}
