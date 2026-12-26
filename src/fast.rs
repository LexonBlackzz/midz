//! Fast blocks: long repeats are cut out (any length, any distance), LZMA2 packs what is left.
//!
//! An .xz stream of: 4 varints (sizes of the parts below, literals last), then
//!   literal bytes before each match | match length - MIN | match source | the literals
//! A source is 0..2 = same distance as the last / 2nd / 3rd last different one, else distance + 2.
use crate::{next_event, Res, Tick, Unit};
use liblzma::stream::{Check, Filters, LzmaOptions, Stream, PRESET_EXTREME};
use std::io::Read;

const MIN: usize = 64; // LZMA2 is better at the shorter ones
const BITS: u32 = 20;
const WAYS: usize = 4;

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
/// `r`, about `len` bytes, as an .xz stream.
pub fn xz(r: impl Read, len: usize) -> Res<Vec<u8>> {
    let mut o = LzmaOptions::new_preset(9 | PRESET_EXTREME)?;
    o.dict_size((len as u32).clamp(1 << 16, 1 << 30)); // no bigger than useful: the decoder allocates it
    let xz = Stream::new_stream_encoder(Filters::new().lzma2(&o), Check::Crc32)?;
    let mut out = vec![];
    liblzma::read::XzEncoder::new_stream(r, xz).read_to_end(&mut out)?;
    Ok(out)
}

/// The last few places each 24-byte string was seen at the start of an event.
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
    let (mut runs, mut lens, mut dists, mut lits) = (vec![], vec![], vec![], vec![]);
    let mut table = Table(vec![[0; WAYS]; 1 << BITS]);
    let mut reps = [0usize; 3];
    let (mut p, mut lit) = (0, 0); // lit = where the pending literals start
    let mut unit_end = 0;
    for u in units {
        unit_end += u.len;
        let track = u.cont || raw[p..unit_end].starts_with(b"MTrk");
        if !track { p = unit_end; continue } // literal
        if !u.cont { p = (p + 8).min(unit_end) }
        let mut st = 0u8;
        while p < unit_end {
            // the longest match, with a small preference for a distance used just before
            let (mut len, mut dist, mut src) = (0, 0, 3);
            for (i, &r) in reps.iter().enumerate() {
                if r == 0 || r > p { continue }
                let l = same(raw, p - r, p, unit_end);
                if l > len { (len, dist, src) = (l, r, i) }
            }
            if let Some(e) = table.at(raw, p) {
                for &q in e.iter().filter(|&&q| q > 0 && q as usize <= p) {
                    let q = q as usize - 1;
                    let l = same(raw, q, p, unit_end);
                    if l > len + 8 * (src < 3) as usize { (len, dist, src) = (l, p - q, 3) }
                }
            }
            table.add(raw, p);
            // whole events only
            let (start, limit) = (p, p + len);
            while let Some(q) = next_event(&raw[..limit], p, &mut { st }) {
                if len < MIN { break }
                next_event(&raw[..limit], p, &mut st);
                p = q;
                // ponytail: only the start of a long match is indexed; its source already is
                if p < limit && p - start < 4096 { table.add(raw, p) }
            }
            if p - start >= MIN {
                put(&mut runs, start - lit);
                put(&mut lens, p - start - MIN);
                put(&mut dists, if src < 3 { src } else { dist + 2 });
                lits.extend_from_slice(&raw[lit..start]);
                lit = p;
                reps.copy_within(0..src.min(2), 1);
                reps[0] = dist;
            } else if p == start {
                p = next_event(&raw[..unit_end], p, &mut st).unwrap_or(unit_end);
            }
        }
    }
    lits.extend_from_slice(&raw[lit..]);
    let mut all = vec![];
    let parts = [runs, lens, dists, lits];
    for v in &parts { put(&mut all, v.len()) }
    for v in &parts { all.extend_from_slice(v) }
    xz(Watched { left: &all, all: all.len(), raw: raw.len(), told: 0, tick }, all.len())
}

/// `out`: a used buffer, to be filled again.
pub fn unpack(comp: &[u8], len: usize, mut out: Vec<u8>) -> Res<Vec<u8>> {
    let bad = "corrupt block";
    let mut all = vec![];
    // no honest block is bigger than this inside
    liblzma::bufread::XzDecoder::new(comp).take(len as u64 * 2 + 1024).read_to_end(&mut all)?;
    let mut b = &all[..];
    let n = [get(&mut b)?, get(&mut b)?, get(&mut b)?, get(&mut b)?];
    let mut part = |n: usize| -> Res<&[u8]> {
        let (x, rest) = b.split_at_checked(n).ok_or(bad)?;
        b = rest;
        Ok(x)
    };
    let (mut runs, mut lens, mut dists, mut lits) = (part(n[0])?, part(n[1])?, part(n[2])?, part(n[3])?);
    out.clear();
    out.reserve_exact(len);
    let mut reps = [0usize; 3];
    while !runs.is_empty() {
        let (x, rest) = lits.split_at_checked(get(&mut runs)?).ok_or(bad)?;
        lits = rest;
        let mut l = get(&mut lens)? + MIN;
        let d = get(&mut dists)?;
        let dist = if d < 3 { reps[d] } else { d - 2 };
        reps.copy_within(0..d.min(2), 1);
        reps[0] = dist;
        if out.len() + x.len() + l > len || dist == 0 || dist > out.len() + x.len() { return Err(bad.into()) }
        out.extend_from_slice(x);
        // a match may overlap itself: what is copied doubles each round
        let from = out.len() - dist;
        while l > 0 {
            let n = l.min(out.len() - from);
            out.extend_from_within(from..from + n);
            l -= n;
        }
    }
    if out.len() + lits.len() != len { return Err(bad.into()) }
    out.extend_from_slice(lits);
    Ok(out)
}
