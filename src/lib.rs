//! midz: compressed archive format for (black) MIDIs. Multithreaded, seekable and streamable.
//!
//!   "MIDZ", '1' (the version), 'f' (fast) or 'm' (max), u32 index size, u64 index hash, index, blocks...
//!   FORMAT.md has the details, for whoever wants to write their own reader.
//!
//! The index lists every file's tracks, their sizes, and which block they sit in; track starts are the
//! running sums. Identical tracks are stored once. Blocks decode independently of each other.
//! Fast blocks are described in fast.rs. Max ones are, for each event, [does it go on like the match it is in?], and if not, for
//! each byte, [is it the one most contexts expect?], and if not, its bits, all context-mixed. Deep inside a match its length is
//! coded instead. The MIDI parser only supplies *predictions*, so any input round-trips, valid MIDI or not.
use std::collections::{BTreeMap, HashMap};
use std::hash::Hasher;
use std::io::{self, Read, Write};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};

mod fast;
use fast::{get, put, unxz};

/// Called from any thread with a number of raw bytes just dealt with.
pub type Tick<'a> = &'a (dyn Fn(u64) + Sync);
pub type Res<T> = Result<T, Box<dyn std::error::Error>>;
pub const MAGIC: &[u8; 5] = b"MIDZ1"; // with the version; then 'f' = fast (LZMA2), 'm' = max (context mixing)
pub const BLOCK: usize = 64; // default MiB of raw MIDI per block; bigger = smaller archive, less parallel
pub const MOST: usize = 512; // and at most
// A tiny file can claim to be anything. These keep what it does to memory within bounds:
const INDEX: u64 = 16 << 20; // bytes in an index (a song of 142 GB has 120 KB)
const ROOM: u64 = 4 << 30; // memory for the blocks unpacked at a time (but one always is),
const KEPT: u64 = if cfg!(test) { 20_000 } else { 4 << 30 }; // and for those kept until a track comes again (a quarter of it in a `Reader`). More are unpacked again then.
const BEHIND: usize = 16; // zeros behind each block, see `Piece::and_behind`
const MINRUN: u32 = 12; // matched bytes needed before we bother coding a run
const LONG: usize = 24; // bytes hashed by the long / short match finders
const SHORT: usize = 8;
const NCTX: usize = 12;
const NSET: usize = 3; // contexts made from the likely values
const VOTERS: usize = NCTX + 2; // the contexts and both matches
const NIN: usize = 32; // inputs of the mixer: two for each of 16 counters
const SLOTBITS: u32 = 20; // counters per context: these for bits,
const GUESSBITS: u32 = 20; // and these for bytes
const RUN: u32 = 1500; // a match this long goes on for a coded number of bytes,
const TAIL: usize = 8192; // of which the model sees only the last so many

// ---------- arithmetic coder; one `bit()` both encodes and decodes ----------
struct Ac<'a> {
    lo: u32,
    hi: u32,
    x: u32,
    out: Option<Vec<u8>>, // Some = encoding
    inp: &'a [u8],
    over: u32, // bytes asked for behind the end
}
impl<'a> Ac<'a> {
    fn enc() -> Self {
        Ac { lo: 0, hi: !0, x: 0, out: Some(vec![]), inp: &[], over: 0 }
    }
    fn dec(inp: &'a [u8]) -> Self {
        let mut a = Ac { lo: 0, hi: !0, x: 0, out: None, inp, over: 0 };
        for _ in 0..4 {
            a.x = a.x << 8 | a.next();
        }
        a
    }
    fn next(&mut self) -> u32 {
        let Some((b, rest)) = self.inp.split_first() else { self.over += 1; return 0 };
        self.inp = rest;
        *b as u32
    }
    /// p = P(bit==1) in 1..65535 / 65536
    #[inline(always)]
    fn bit(&mut self, b: u32, p: u32) -> u32 {
        let mid = self.lo + ((self.hi - self.lo) as u64 * p as u64 >> 16) as u32;
        let b = if self.out.is_some() { b } else { (self.x <= mid) as u32 };
        if b != 0 { self.hi = mid } else { self.lo = mid + 1 }
        if (self.lo ^ self.hi) >> 24 == 0 { self.shift() }
        b
    }
    #[inline(never)]
    fn shift(&mut self) {
        while (self.lo ^ self.hi) >> 24 == 0 {
            if let Some(w) = self.out.as_mut() { w.push((self.hi >> 24) as u8) } else { self.x = self.x << 8 | self.next() }
            self.lo <<= 8;
            self.hi = self.hi << 8 | 255;
        }
    }
    fn finish(self) -> Vec<u8> {
        let mut w = self.out.unwrap();
        w.extend(self.lo.wrapping_add(1).max(self.lo).to_be_bytes());
        w
    }
}
/// Adaptive-bit number coder (Elias-gamma shaped).
struct Num(Vec<u16>);
impl Num {
    fn new() -> Self {
        Num(vec![32768; 64 * 4 + 64 * 64])
    }
    fn b(&mut self, ac: &mut Ac, b: u64, i: usize) -> u32 {
        let p = &mut self.0[i];
        let b = ac.bit(b as u32 & 1, (*p as u32).clamp(32, 65503));
        if b != 0 { *p += (65535 - *p) >> 4 } else { *p -= *p >> 4 }
        b
    }
    fn code(&mut self, ac: &mut Ac, v: u32) -> u32 {
        let v = v as u64 + 1;
        let mut n = 1usize;
        for i in (0..6).rev() {
            n = n << 1 | self.b(ac, v.ilog2() as u64 >> i, n) as usize;
        }
        let nb = (n & 63).min(32); // (more only if damaged)
        let mut r = 1u64;
        for i in (0..nb).rev() {
            // top 3 mantissa bits get full context, the rest only their position
            let c = if nb - i <= 3 { r as usize } else { 8 + i };
            r = r << 1 | self.b(ac, v >> i, 256 + nb * 64 + c) as u64;
        }
        (r - 1) as u32
    }
}

// ---------- MIDI parser: where are we, and what is probably next ----------
#[derive(Clone, Copy, PartialEq, Debug)]
enum F { Hdr, Delta, Status, D1, D2, MetaType, Len, Data }
#[derive(Clone, Copy, Default)]
struct Note { ch: u8, key: u8, vel: u8, dead: bool, tick: u32, next: u32 }
const NR: usize = 1 << 16; // remembered note-ons
struct Midi {
    f: F,
    hdr: u64,
    hn: u32,
    left: u32, // bytes left in chunk
    dlen: u32,
    delta: u32,
    st: u8,
    d1: u8,
    ev: [u32; 8],   // last events: status, d1, d2
    dl: [u32; 4],   // last deltas
    nzd: [u32; 2],  // last nonzero deltas
    cur: u32,       // hash of the bytes of the current event
    now: u32,
    notes: Vec<Note>,
    seq: u32,
    head: Vec<u32>, // per channel/key FIFO of sounding notes, 0 = none
    tail: Vec<u32>,
    oldest: u32,
    lastoff: u32,
    dur: u32,
    dir: u32, // did the last offs walk forwards / backwards / from the oldest?
    run: [u32; 2], // events of same type in a row; previous such count
    keyvel: Vec<u8>,
    lastdur: Vec<u32>,  // per channel/key
    live: [u128; 16],   // per channel, the keys that sound
    free: [u128; 16],   // and those released at this tick
    ctl: Vec<u8>,
    a: Note, b: Note, c: Note,
}
impl Midi {
    fn new() -> Self {
        let mut m = Midi { f: F::Hdr, hdr: 0, hn: 0, left: 0, dlen: 0, delta: 0, st: 0, d1: 0, ev: [0; 8], dl: [0; 4],
            nzd: [0; 2], cur: 0, now: 0, notes: vec![Note { dead: true, ..Default::default() }; NR], seq: 1, head: vec![0; 2048],
            tail: vec![0; 2048], oldest: 1, lastoff: 0, dur: 0, dir: 0, run: [0; 2], keyvel: vec![0; 4096], lastdur: vec![0; 2048], live: [0; 16], free: [0; 16], ctl: vec![0; 32768],
            a: Note::default(), b: Note::default(), c: Note::default() };
        m.reset();
        m
    }
    fn reset(&mut self) {
        self.now = 0;
        self.head.fill(0);
        self.live = [0; 16];
        self.free = [0; 16];
        self.oldest = self.seq;
        self.lastoff = self.seq;
        self.cur = 0;
        self.delta = 0;
    }
    /// A unit begins: at its 8-byte header, or (continued track) at an event.
    fn start(&mut self, cont: bool) {
        self.hn = 0;
        self.left = !0;
        self.dlen = 0;
        self.reset();
        self.f = if cont { F::Delta } else { F::Hdr };
    }
    fn alive(&self, s: u32) -> bool {
        s < self.seq && self.seq - s < NR as u32 && !self.notes[s as usize % NR].dead
    }
    /// Refresh the three "which note ends next" guesses.
    fn guess(&mut self) {
        let none = Note { dead: true, ..Default::default() };
        let get = |m: &Self, s: u32| if m.alive(s) { m.notes[s as usize % NR] } else { none };
        self.a = (1..9).map(|i| get(self, self.lastoff + i)).find(|n| !n.dead).unwrap_or(none);
        self.b = (1..9).map(|i| get(self, self.lastoff.wrapping_sub(i))).find(|n| !n.dead).unwrap_or(none);
        while self.oldest < self.seq && !self.alive(self.oldest) {
            self.oldest += 1;
        }
        self.c = get(self, self.oldest);
    }
    fn event(&mut self, d2: u8) {
        let (t, k) = (self.st >> 4, (self.st as usize & 15) << 7 | self.d1 as usize & 127);
        if t == 9 && d2 > 0 {
            let s = self.seq;
            self.notes[s as usize % NR] = Note { ch: self.st & 15, key: self.d1, vel: d2, dead: false, tick: self.now, next: 0 };
            if self.head[k] != 0 && self.alive(self.tail[k]) {
                self.notes[self.tail[k] as usize % NR].next = s;
            } else {
                self.head[k] = s;
            }
            self.tail[k] = s;
            self.seq += 1;
            self.live[k >> 7] |= 1 << (k & 127);
            self.free[k >> 7] &= !(1 << (k & 127));
        } else if t == 8 || t == 9 {
            let s = self.head[k];
            if s != 0 && self.alive(s) {
                let n = self.notes[s as usize % NR];
                let is = |x: Note| (!x.dead && x.key == n.key && x.ch == n.ch) as u32;
                self.dir = self.dir << 3 & 63 | is(self.a) << 2 | is(self.b) << 1 | is(self.c);
                self.notes[s as usize % NR].dead = true;
                self.head[k] = n.next;
                self.lastoff = s;
                self.dur = self.now.wrapping_sub(n.tick);
                self.lastdur[k] = self.dur;
                self.free[k >> 7] |= 1 << (k & 127);
                if n.next == 0 { self.live[k >> 7] &= !(1 << (k & 127)) }
            } else {
                self.head[k] = 0;
                self.live[k >> 7] &= !(1 << (k & 127));
            }
        }
        if t == 8 || t == 9 {
            self.keyvel[(t as usize & 1) << 11 | k] = d2;
        } else if t == 11 {
            self.ctl[k] = d2;
        }
    }
    fn end_event(&mut self, d2: u8) {
        let e = (self.st as u32) << 16 | (self.d1 as u32) << 8 | d2 as u32;
        if (self.ev[0] ^ e) >> 20 == 0 && self.delta == 0 {
            self.run[0] += 1;
        } else {
            self.run = [1, self.run[0]];
        }
        self.ev.copy_within(0..7, 1);
        self.ev[0] = e;
        self.dl.copy_within(0..3, 1);
        self.dl[0] = self.delta;
        if self.delta != 0 {
            self.nzd = [self.delta, self.nzd[0]];
        }
        self.delta = 0;
        self.cur = 0;
        self.f = F::Delta;
    }
    /// Consume one byte.
    #[inline]
    fn step(&mut self, b: u8) {
        self.cur = (self.cur + b as u32 + 1).wrapping_mul(0x2F0B4C47);
        if self.f == F::Hdr {
            self.hdr = self.hdr << 8 | b as u64;
            self.hn += 1;
            if self.hn == 8 {
                self.hn = 0;
                self.left = self.hdr as u32;
                self.reset();
                let trk = self.hdr >> 32 == u32::from_be_bytes(*b"MTrk") as u64;
                self.f = if self.left == 0 { F::Hdr } else if trk { F::Delta } else { F::Data };
                self.dlen = if trk { 0 } else { self.left };
            }
            return;
        }
        match self.f {
            F::Delta => {
                self.delta = self.delta << 7 | b as u32 & 127;
                if b < 128 {
                    self.now = self.now.wrapping_add(self.delta);
                    if self.delta != 0 { self.free = [0; 16] }
                    self.f = F::Status;
                }
            }
            F::Status => {
                if b < 0x80 {
                    self.d1 = b; // running status
                    self.after_d1(b)
                } else {
                    self.st = b;
                    self.f = if b == 0xff { F::MetaType } else if b >= 0xf0 { F::Len } else { F::D1 };
                    self.dlen = 0;
                }
            }
            F::D1 => { self.d1 = b; self.after_d1(b) }
            F::D2 => { self.event(b); self.end_event(b) }
            F::MetaType => { self.d1 = b; self.f = F::Len }
            F::Len => {
                self.dlen = self.dlen << 7 | b as u32 & 127;
                if b < 128 {
                    if self.dlen == 0 { self.end_event(0) } else { self.f = F::Data }
                }
            }
            F::Data => {
                self.dlen -= 1;
                if self.dlen == 0 { self.end_event(0) }
            }
            F::Hdr => unreachable!(),
        }
        self.left -= 1;
        if self.left == 0 {
            self.f = F::Hdr;
        }
    }
    /// Does this key's note sound, and is it as old now as the one before it got?
    fn due(&self, k: usize) -> (bool, bool) {
        let s = self.head[k];
        let live = s != 0 && self.alive(s);
        (live, live && self.now.wrapping_sub(self.notes[s as usize % NR].tick) == self.lastdur[k])
    }
    /// Which values could this byte plausibly take? Three sets, for the status (less 0x80) and key bytes of notes.
    #[inline(always)]
    fn likely(&self) -> ([u128; 3], usize) {
        let (t, ch) = (self.st >> 4, self.st as usize & 15);
        if self.f == F::Status {
            let on = |m: &[u128; 16]| (0..16).fold(0u128, |r, c| r | ((m[c] != 0) as u128) << c);
            let (l, f) = (on(&self.live), on(&self.free));
            return ([l | f << 16, l, f << 16], 1);
        }
        if self.f != F::D1 || t != 8 && t != 9 { return ([0; 3], 0) }
        let (mut m, mut same, mut due) = (self.live[ch], 0, 0);
        let tick = self.notes[if t == 8 { self.lastoff } else { self.seq - 1 } as usize % NR].tick;
        while m != 0 {
            let k = m.trailing_zeros() as usize;
            m &= m - 1;
            let s = self.notes[self.head[ch << 7 | k] as usize % NR].tick;
            same |= ((s == tick) as u128) << k;
            due |= ((self.now.wrapping_sub(s) == self.lastdur[ch << 7 | k]) as u128) << k;
        }
        if t == 8 { ([self.live[ch], same, due], 2) } else { ([self.free[ch], same, self.live[ch]], 3) }
    }
    fn after_d1(&mut self, b: u8) {
        if matches!(self.st >> 4, 0xc | 0xd) { self.end_event(b) } else { self.f = F::D2 }
    }
    #[inline(always)]
    fn contexts(&mut self) -> [u32; NCTX] {
        let mut c = [0; 16];
        if self.f == F::Delta || self.f == F::D1 {
            self.guess();
        }
        let (e, d) = (&self.ev, &self.dl);
        let (st, ty) = (self.st as u32, self.st as u32 >> 4);
        let cur = self.cur;
        let key = |i: usize| e[i] >> 8 & 255;
        let ex = |n: &Note| if n.dead { 9999 } else { n.tick.wrapping_add(self.dur).wrapping_sub(self.now).wrapping_add(500).min(5000) };
        let id = |n: &Note| if n.dead { 0xffff } else { (n.ch as u32) << 8 | n.key as u32 };
        let r = [self.run[0].min(255), self.run[1].min(255)];
        c[0] = cur;
        c[1] = h(&[cur, e[0]]);
        c[2] = h(&[cur, e[0], d[0], e[1]]);
        c[3] = h(&[cur, e[0], d[0], e[1], d[1], e[2]]);
        c[4] = h(&[cur, e[0], d[0], e[1], d[1], e[2], d[2], e[3], d[3], e[4]]);
        let s: [u32; 8] = match self.f {
            F::Delta => [
                h(&[cur, e[0] >> 20, r[0], r[1]]),
                h(&[cur, e[0] >> 20, ex(&self.c)]),
                h(&[cur, e[0] >> 20, ex(&self.a), ex(&self.b)]),
                h(&[cur, e[0] >> 16, d[0], d[1], d[2], d[3]]),
                h(&[cur, self.nzd[0], self.nzd[1], e[0] >> 20, r[0]]),
                h(&[cur, e[0] >> 20, e[1] >> 20, e[2] >> 20, e[3] >> 20, d[0]]),
                h(&[cur, ex(&self.a), ex(&self.c), r[0], self.dur]),
                h(&[cur, e[0] >> 8, self.nzd[0]]),
            ],
            F::Status => [
                h(&[self.delta, e[0] >> 16, r[0], r[1]]),
                h(&[self.delta.min(1), id(&self.a) >> 8, ex(&self.a) , e[0] >> 16]),
                h(&[self.delta.min(1), id(&self.c) >> 8, ex(&self.c), e[0] >> 16]),
                h(&[self.delta.min(1), e[0] >> 16, e[1] >> 16, e[2] >> 16, e[3] >> 16, e[4] >> 16]),
                h(&[self.delta, id(&self.b) >> 8, ex(&self.b), e[0] >> 16]),
                h(&[e[0] >> 16, (e[0] >> 16).wrapping_sub(e[1] >> 16), (e[1] >> 16).wrapping_sub(e[2] >> 16), self.delta.min(1)]),
                h(&[e[0], self.delta.min(1), r[0]]),
                h(&[self.dur, self.delta, e[0] >> 20, id(&self.c) >> 8]),
            ],
            F::D1 => [
                h(&[ty, id(&self.a), self.dir, st & 15]),
                h(&[ty, id(&self.b), self.dir, st & 15]),
                h(&[ty, id(&self.c), self.dir, st & 15]),
                h(&[st, key(0), key(0).wrapping_sub(key(1)), key(1).wrapping_sub(key(2)), e[0] >> 20]),
                h(&[ty, key(0), key(1), key(2), key(3)]),
                h(&[ty, id(&self.a), id(&self.b), e[0] >> 16]),
                h(&[st, key(r[0] as usize & 7), r[0], key(0)]),
                h(&[ty, key(0), key(0).wrapping_sub(key(1)), e[0] >> 20, self.delta.min(1)]),
            ],
            F::D2 => {
                let k = (self.st as usize & 15) << 7 | self.d1 as usize & 127;
                let kv = if ty == 11 { self.ctl[k] } else { self.keyvel[(ty as usize & 1) << 11 | k] } as u32;
                let on = self.head[k];
                let onv = if self.alive(on) { self.notes[on as usize % NR].vel as u32 } else { 999 };
                let same = e.iter().find(|x| *x >> 16 == st).map_or(999, |x| x & 255);
                let samet = e.iter().find(|x| *x >> 20 == ty).map_or(999, |x| x & 255);
                [
                    h(&[ty, kv]),
                    h(&[ty, same, samet]),
                    h(&[ty, onv, same]),
                    h(&[st, kv, self.d1 as u32, same]),
                    h(&[ty, e[0] & 255, e[1] & 255, e[2] & 255, e[3] & 255]),
                    h(&[ty, same, self.d1 as u32, self.delta]),
                    h(&[ty, samet, r[0], r[1]]),
                    h(&[ty, same, e[0], self.delta]),
                ]
            }
            _ => [h(&[self.dlen, self.d1 as u32, cur]), self.dlen, h(&[self.hn, cur]), self.hn, self.d1 as u32, h(&[st, self.dlen]),
                  h(&[self.d1 as u32, self.hdr as u32 & 255]), h(&[self.hn, self.hdr as u32 & 0xffff])],
        };
        c[5..13].copy_from_slice(&s);
        for (i, x) in c.iter_mut().enumerate() {
            *x = h(&[*x, i as u32, self.f as u32]);
        }
        // (what the others say about as well is left out)
        [c[0], c[1], c[2], c[4], c[5], c[8], c[9], c[10], c[11], 0, 0, 0]
    }
}
#[inline]
fn h(v: &[u32]) -> u32 {
    let mut a = 0x9E3779B97F4A7C15u64;
    for &x in v {
        a = (a ^ x as u64).wrapping_mul(0xD6E8FEB86659FD93);
        a ^= a >> 32;
    }
    a as u32
}

// ---------- logistic mixing ----------
// Only + - * / on floats (no libm), so archives decode identically on every machine.
fn squash(x: f32) -> f32 {
    // e^-x = (e^(-x/16))^16
    let y = x.clamp(-11.5, 11.5) * (-1.0 / 16.0);
    let mut e = 1.0 + y * (1.0 + y * (0.5 + y * (1.0 / 6.0 + y * (1.0 / 24.0))));
    for _ in 0..4 {
        e *= e;
    }
    1.0 / (1.0 + e)
}
/// Inputs, and the weights they get: of two sets, whose answers are averaged.
type Row = [f32; NIN];
#[derive(Clone)]
#[repr(align(32))]
struct Weights(Row);
/// The step for each bit. `v` = what the contexts say (16 for the CPU's sake, the last is empty), and `exp` = the expected bit, -1 or 1, 0 = none.
/// Gives the inputs, the chance of a 1, and what each set of weights thinks.
#[inline(always)]
fn guess_plain(v: &[u32; 16], exp: f32, stretch: &[f32; 4096], w: &Row, w2: &Row) -> (Row, [f32; 3]) {
    let mut x = [0f32; NIN];
    for j in 0..16 {
        let p = v[j] >> 20;
        x[j] = stretch[p as usize];
        x[16 + j] = (p as f32 - 2048.0) * (1.0 / 1024.0) + if v[j] & 1023 > 3 { x[j] } else { 0.0 };
    }
    (x[15], x[31]) = (exp, 0.3);
    let dot = |w: &Row| {
        let s: [f32; 8] = std::array::from_fn(|i| (w[i] * x[i] + w[i + 8] * x[i + 8]) + (w[i + 16] * x[i + 16] + w[i + 24] * x[i + 24]));
        ((s[0] + s[4]) + (s[2] + s[6])) + ((s[1] + s[5]) + (s[3] + s[7]))
    };
    let (a, b) = (dot(w), dot(w2));
    (x, [squash((a + b) * 0.5), squash(a), squash(b)])
}
/// `to` = the bit as a probability, `g` = how far each set of weights moves.
#[inline(always)]
fn learn_plain(v: &mut [u32; 16], to: f32, x: &Row, w: &mut Row, w2: &mut Row, g: [f32; 2]) {
    for i in 0..NIN {
        w[i] += g[0] * x[i];
        w2[i] += g[1] * x[i];
    }
    for j in 0..16 {
        let (p, n) = ((v[j] >> 10) as f32, v[j] & 1023);
        v[j] = ((p + (to - p) / (n as f32 + 1.6)) as u32) << 10 | (n + 1).min(LIMIT.0[j]);
    }
}
/// The same for CPUs with AVX2: every step rounds as above.
#[cfg(target_arch = "x86_64")]
mod wide {
    use super::*;
    use std::arch::x86_64::*;
    /// SAFETY of both: the CPU must have AVX2.
    #[inline]
    #[target_feature(enable = "avx2")]
    pub unsafe fn guess(v: &[u32; 16], exp: f32, stretch: &[f32; 4096], w: &Row, w2: &Row) -> (Row, [f32; 3]) {
        let mut x = [_mm256_setzero_ps(); 4];
        for j in 0..2 {
            let v = _mm256_loadu_si256(v.as_ptr().add(j * 8) as _);
            let p = _mm256_srli_epi32::<20>(v);
            let st = _mm256_i32gather_ps::<4>(stretch.as_ptr(), p);
            let sure = _mm256_cmpgt_epi32(_mm256_and_si256(v, _mm256_set1_epi32(1023)), _mm256_set1_epi32(3));
            let lin = _mm256_mul_ps(_mm256_sub_ps(_mm256_cvtepi32_ps(p), _mm256_set1_ps(2048.0)), _mm256_set1_ps(1.0 / 1024.0));
            x[j] = st;
            x[j + 2] = _mm256_add_ps(lin, _mm256_and_ps(st, _mm256_castsi256_ps(sure)));
        }
        x[1] = _mm256_blend_ps::<0x80>(x[1], _mm256_set1_ps(exp));
        x[3] = _mm256_blend_ps::<0x80>(x[3], _mm256_set1_ps(0.3));
        let dot = |w: &Row| {
            let t = |i: usize| _mm256_mul_ps(_mm256_loadu_ps(w.as_ptr().add(i * 8)), x[i]);
            let s = _mm256_add_ps(_mm256_add_ps(t(0), t(1)), _mm256_add_ps(t(2), t(3)));
            let s = _mm_add_ps(_mm256_castps256_ps128(s), _mm256_extractf128_ps::<1>(s));
            _mm_add_ps(s, _mm_movehl_ps(s, s))
        };
        let s = _mm_unpacklo_ps(dot(w), dot(w2)); // both sets' first halves, then their second
        let s = _mm_add_ps(s, _mm_movehl_ps(s, s));
        let avg = _mm_mul_ps(_mm_add_ps(s, _mm_shuffle_ps::<1>(s, s)), _mm_set1_ps(0.5));
        let a = _mm_movelh_ps(_mm_unpacklo_ps(avg, s), _mm_shuffle_ps::<1>(s, s)); // mean, first, second, .
        // squash
        let one = _mm_set1_ps(1.0);
        let y = _mm_mul_ps(_mm_min_ps(_mm_max_ps(a, _mm_set1_ps(-11.5)), _mm_set1_ps(11.5)), _mm_set1_ps(-1.0 / 16.0));
        let mut e = _mm_set1_ps(1.0 / 24.0);
        for k in [1.0 / 6.0, 0.5, 1.0, 1.0] { e = _mm_add_ps(_mm_set1_ps(k), _mm_mul_ps(y, e)) }
        for _ in 0..4 { e = _mm_mul_ps(e, e) }
        let p: [f32; 4] = std::mem::transmute(_mm_div_ps(one, _mm_add_ps(one, e)));
        (std::mem::transmute(x), [p[0], p[1], p[2]])
    }
    #[inline]
    #[target_feature(enable = "avx2")]
    pub unsafe fn learn(v: &mut [u32; 16], to: f32, x: &Row, w: &mut Row, w2: &mut Row, g: [f32; 2]) {
        for i in 0..4 {
            let x = _mm256_loadu_ps(x.as_ptr().add(i * 8));
            for (w, g) in [(w.as_mut_ptr(), g[0]), (w2.as_mut_ptr(), g[1])] {
                let w = w.add(i * 8);
                _mm256_storeu_ps(w, _mm256_add_ps(_mm256_loadu_ps(w), _mm256_mul_ps(_mm256_set1_ps(g), x)));
            }
        }
        for j in 0..2 {
            let at = v.as_mut_ptr().add(j * 8) as *mut __m256i;
            let v = _mm256_loadu_si256(at);
            let (p, n) = (_mm256_cvtepi32_ps(_mm256_srli_epi32::<10>(v)), _mm256_and_si256(v, _mm256_set1_epi32(1023)));
            let p = _mm256_add_ps(p, _mm256_div_ps(_mm256_sub_ps(_mm256_set1_ps(to), p), _mm256_add_ps(_mm256_cvtepi32_ps(n), _mm256_set1_ps(1.6))));
            let n = _mm256_min_epi32(_mm256_add_epi32(n, _mm256_set1_epi32(1)), _mm256_loadu_si256(LIMIT.0.as_ptr().add(j * 8) as _));
            _mm256_storeu_si256(at, _mm256_or_si256(_mm256_slli_epi32::<10>(_mm256_cvttps_epi32(p)), n));
        }
    }
}
/// One yes/no question ("does the match go on?") answered from a few small contexts.
struct Flag { p: Vec<u16>, w: Vec<[f32; FN]> }
const FN: usize = 8;
impl Flag {
    fn new() -> Self {
        Flag { p: vec![60000; FN << 16], w: vec![[0.3; FN]; 64] }
    }
    fn code(&mut self, ac: &mut Ac, b: bool, ctx: &[u32; FN], sel: usize, stretch: &[f32]) -> bool {
        let at: [usize; FN] = std::array::from_fn(|i| i << 16 | (ctx[i] >> 16) as usize);
        let x: [f32; FN] = std::array::from_fn(|i| stretch[(self.p[at[i]] >> 4) as usize]);
        let w = &mut self.w[sel];
        let p = squash(w.iter().zip(&x).map(|(a, b)| a * b).sum::<f32>());
        let b = ac.bit(b as u32, ((p * 65536.0) as u32).clamp(1, 65535));
        let g = (b as f32 - p) * 0.005;
        for i in 0..FN {
            w[i] += g * x[i];
            let p = &mut self.p[at[i]];
            if b != 0 { *p += (65535 - *p) >> 5 } else { *p -= *p >> 5 }
        }
        b != 0
    }
}
#[derive(Clone)]
#[repr(align(64))]
struct Line([u32; 16]);
struct Mixer {
    stretch: Box<[f32; 4096]>,
    tab: Vec<Line>, // 22-bit probabilities << 10 | count
    w: Vec<Weights>,
    w2: Vec<Weights>,
    seen: Vec<u32>, // the same for the sets
    bits: f32, // coded so far
}
impl Mixer {
    fn new() -> Self {
        // invert squash numerically
        let mut stretch = Box::new([0f32; 4096]);
        let mut x = -9.0f32;
        for (i, s) in stretch.iter_mut().enumerate() {
            while x < 9.0 && squash(x) < (i as f32 + 0.5) / 4096.0 {
                x += 1.0 / 512.0;
            }
            *s = x;
        }
        Mixer { stretch, tab: vec![Line([1 << 31; 16]); NCTX << SLOTBITS >> 4], w: vec![Weights([0.15; NIN]); 8 * 256 * 16], w2: vec![Weights([0.15; NIN]); 1024 + 8 * 256 * 8], seen: vec![1 << 31; NSET << 16], bits: 0.0 }
    }
    #[inline(always)]
    fn byte<const WIDE: bool>(&mut self, ac: &mut Ac, b: u8, ctx: &[u32; NCTX], sel: usize, sel2: usize, exp: Option<u8>, mut sets: [u128; 3], kind: usize) -> u8 {
        let mut c0 = 1u32;
        let exp = exp.map_or(0, |e| e as u32 | 256);
        let w = self.w[sel * 256..].first_chunk_mut::<256>().unwrap();
        self.bits += 8.0;
        let r = 0.0015 + 0.012 / (1.0 + self.bits / 3e6);
        for half in [4, 0] {
            // What four bits need of a context is side by side, in one of two places.
            let x: [u32; NCTX] = std::array::from_fn(|j| ctx[j] ^ c0.wrapping_mul(0x9E3779B1));
            let mut line: [usize; NCTX] = std::array::from_fn(|j| j << (SLOTBITS - 4) | x[j].wrapping_mul(0x2545F491) as usize >> (36 - SLOTBITS));
            #[cfg(target_arch = "x86_64")]
            // SAFETY: prefetching can't fault.
            for l in line { unsafe { std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(self.tab.as_ptr().wrapping_add(l) as *const i8) } }
            for (l, x) in line.iter_mut().zip(x) {
                let x = x.wrapping_mul(0x9E3779B1) | 1;
                let (a, b) = (*l, *l ^ 1);
                if self.tab[a].0[0] == x { continue }
                if self.tab[b].0[0] == x { *l = b; continue }
                *l = if self.tab[a].0[1] & 1023 <= self.tab[b].0[1] & 1023 { a } else { b };
                self.tab[*l].0 = [1 << 31; 16];
                self.tab[*l].0[0] = x;
            }
            let mut nib = 1;
            for i in (half..half + 4).rev() {
                // How many likely values begin with a 0 from here, and with a 1: 0, 1, 2 or more.
                let mut q = [0usize; 3];
                let mut halves = [[0u128; 2]; 3];
                let e = if exp >> (i + 1) != c0 { 2 } else { (exp >> i & 1) as usize };
                if kind > 0 {
                    for j in 0..3 {
                        halves[j] = if i == 7 { if kind == 1 { [0, sets[j]] } else { [sets[j], 0] } } else { [sets[j] & (1 << (1 << i)) - 1, sets[j] >> (1 << i)] };
                        let n = |m: u128| (m != 0) as usize + (m & m.wrapping_sub(1) != 0) as usize;
                        q[j] = n(halves[j][0]) * 3 + n(halves[j][1]);
                    }
                }
                let at = [
                    (q[0] * 9 + q[1]) * 4 + e << 2 | kind,
                    1 << 16 | (q[0] * 81 + q[1] * 9 + q[2]) * 4 + e << 2 | kind,
                    2 << 16 | (q[0].min(8) * 9 + q[2]) << 8 | c0 as usize,
                ];
                let mut v = [1u32 << 31; 16];
                for j in 0..NCTX { v[j] = tab(line[j], nib, None, &mut self.tab) }
                for j in 0..NSET { v[NCTX + j] = self.seen[at[j]] }
                let e = [-1.0, 1.0, 0.0][e];
                let w = &mut w[c0 as usize & 255].0;
                let w2 = &mut self.w2[if kind > 0 { 1 << 14 | kind << 8 | q[0] * 9 + q[2] } else { sel2 << 8 | c0 as usize }].0;
                // SAFETY: `WIDE` means there is AVX2.
                #[cfg(target_arch = "x86_64")]
                let (x, [p, a, b2]) = if WIDE { unsafe { wide::guess(&v, e, &self.stretch, w, w2) } } else { guess_plain(&v, e, &self.stretch, w, w2) };
                #[cfg(not(target_arch = "x86_64"))]
                let (x, [p, a, b2]) = guess_plain(&v, e, &self.stretch, w, w2);
                let bit = ac.bit((b >> i & 1) as u32, ((p * 65536.0) as i32 as u32).clamp(1, 65535));
                // each set learns from its own error, which keeps both honest
                let to = bit as f32;
                let g = [(to - a) * r, (to - b2) * r * 0.5];
                #[cfg(target_arch = "x86_64")]
                if WIDE { unsafe { wide::learn(&mut v, to * 4194303.0, &x, w, w2, g) } } else { learn_plain(&mut v, to * 4194303.0, &x, w, w2, g) }
                #[cfg(not(target_arch = "x86_64"))]
                learn_plain(&mut v, to * 4194303.0, &x, w, w2, g);
                for j in 0..NCTX { tab(line[j], nib, Some(v[j]), &mut self.tab); }
                for j in 0..NSET { self.seen[at[j]] = v[NCTX + j] }
                for j in 0..3 { sets[j] = halves[j][bit as usize] }
                c0 = c0 << 1 | bit;
                nib = nib << 1 | bit as usize;
            }
        }
        c0 as u8
    }
}
/// How many bits each context remembers, about.
struct Limits([u32; 16]);
const LIMIT: Limits = { let mut l = [60; 16]; l[0] = 250; l[1] = 250; l[NCTX] = 250; l[NCTX + 1] = 250; l[NCTX + 2] = 250; Limits(l) };
/// Read a counter, or set it.
#[inline(always)]
fn tab(line: usize, i: usize, new: Option<u32>, t: &mut [Line]) -> u32 {
    debug_assert!(line < t.len() && i < 16);
    // SAFETY: `byte` makes lines from the context's number and as many bits as its table has, and 4 bits make `i`.
    let v = unsafe { t.get_unchecked_mut(line).0.get_unchecked_mut(i) };
    if let Some(n) = new { *v = n }
    *v
}

/// The byte each context expects, and how likely the best of those is right. Most bytes need no more than that.
struct Guesser {
    tab: Vec<u32>,        // per context: byte, the one before, how often it was right (4 bits), wrong (2), 10 bits of hash
    trust: Vec<u32>,      // counters as in `Mixer::tab`: is the guess right, if this voter, this sure of it, agrees (or not)?
    w: Vec<Weights>,
    w2: Vec<Weights>,
    n: f32,
}
struct Guess { byte: u8, at: [usize; 15], v: [u32; 16], x: Row, p: [f32; 3], w: usize, w2: usize }
impl Guesser {
    fn new() -> Self {
        Guesser { tab: vec![0; NCTX << GUESSBITS], trust: vec![1 << 31; 1 << 14 | 1 << 13], w: vec![Weights([0.15; NIN]); 128], w2: vec![Weights([0.15; NIN]); 256], n: 0.0 }
    }
    #[inline(always)]
    fn guess<const WIDE: bool>(&mut self, ctx: &[u32; NCTX], f: usize, conf: usize, e: [Option<u8>; 2], len: [u32; 2], stretch: &[f32; 4096]) -> Option<Guess> {
        let mut score = [0f32; 256];
        let mut vote = [(0u8, 0usize); VOTERS]; // byte, and how sure, 0 = not at all
        let slot: [usize; VOTERS] = std::array::from_fn(|j| if j < NCTX { j << GUESSBITS | ctx[j].wrapping_mul(0x2545F491) as usize >> (32 - GUESSBITS) } else { 0 });
        let mut best = (0.0, 0u8);
        for j in 0..VOTERS {
            vote[j] = if j < NCTX {
                let t = self.tab[slot[j]];
                if t >> 22 != ctx[j] & 1023 { (0, 0) } else { (t as u8, (t >> 16 & 63) as usize) }
            } else {
                e[j - NCTX].map_or((0, 0), |b| (b, 1 + len[j - NCTX].min(15).max(len[j - NCTX].min(400) / 16) as usize))
            };
            let (b, sure) = vote[j];
            if sure == 0 { continue }
            let s = &mut score[b as usize];
            *s += stretch[(self.trust[(f << 4 | j) << 7 | sure << 1 | 1] >> 20) as usize].max(0.01);
            if *s > best.0 { best = (*s, b) }
        }
        if best.0 == 0.0 { return None }
        let byte = best.1;
        let mut agree = 0;
        let at: [usize; 15] = std::array::from_fn(|j| if j < VOTERS {
            let (b, sure) = vote[j];
            let yes = sure > 0 && b == byte;
            agree += yes as usize;
            (f << 4 | j) << 7 | sure << 1 | yes as usize
        } else { 1 << 14 | h(&[ctx[1], byte as u32]) as usize & 8191 });
        let mut v = [1 << 31; 16];
        for j in 0..15 { v[j] = self.trust[at[j]] }
        let (w, w2) = (f << 4 | conf, f << 4 | agree);
        let (a, b) = (&self.w[w].0, &self.w2[w2].0);
        // SAFETY: `WIDE` means there is AVX2.
        #[cfg(target_arch = "x86_64")]
        let (x, p) = if WIDE { unsafe { wide::guess(&v, 0.0, stretch, a, b) } } else { guess_plain(&v, 0.0, stretch, a, b) };
        #[cfg(not(target_arch = "x86_64"))]
        let (x, p) = guess_plain(&v, 0.0, stretch, a, b);
        Some(Guess { byte, at, v, x, p, w, w2 })
    }
    #[inline(always)]
    fn learn<const WIDE: bool>(&mut self, g: Option<Guess>, ctx: &[u32; NCTX], b: u8) {
        if let Some(mut g) = g {
            self.n += 1.0;
            let to = (b == g.byte) as u32 as f32;
            let r = 0.0015 + 0.02 / (1.0 + self.n / 2e5);
            let (w, w2) = (&mut self.w[g.w].0, &mut self.w2[g.w2].0);
            let d = [(to - g.p[1]) * r, (to - g.p[2]) * r];
            #[cfg(target_arch = "x86_64")]
            if WIDE { unsafe { wide::learn(&mut g.v, to * 4194303.0, &g.x, w, w2, d) } } else { learn_plain(&mut g.v, to * 4194303.0, &g.x, w, w2, d) }
            #[cfg(not(target_arch = "x86_64"))]
            learn_plain(&mut g.v, to * 4194303.0, &g.x, w, w2, d);
            for j in 0..15 { self.trust[g.at[j]] = g.v[j] }
        }
        for j in 0..NCTX {
            let t = &mut self.tab[j << GUESSBITS | ctx[j].wrapping_mul(0x2545F491) as usize >> (32 - GUESSBITS)];
            let tag = ctx[j] & 1023;
            let (n, miss) = (*t >> 16 & 15, *t >> 20 & 3);
            *t = if *t >> 22 != tag || n == 0 { tag << 22 | 1 << 16 | b as u32 }
                else if *t as u8 == b { *t & !(63 << 16) | (n + 1).min(15) << 16 | (if n & 3 == 3 { miss.saturating_sub(1) } else { miss }) << 20 }
                else if n > 3 { *t & !(63 << 16) | n / 3 << 16 | (miss + 1).min(3) << 20 }
                else { tag << 22 | (miss + 1).min(3) << 20 | 1 << 16 | b as u32 };
        }
    }
}

// ---------- match finding ----------
fn rd8(b: &[u8], p: usize) -> u64 {
    u64::from_le_bytes(b[p..p + 8].try_into().unwrap())
}
#[derive(Clone, Copy, Default)]
struct Match { ptr: usize, len: u32, miss: u32 } // len 0 & ptr 0 = none
struct Finder { tab: Vec<u32>, n: usize, bits: u32, m: Match }
impl Finder {
    fn new(n: usize, bits: u32) -> Self {
        Finder { tab: vec![0; 1 << bits], n, bits, m: Match::default() }
    }
    fn slot(&self, b: &[u8], p: usize) -> usize {
        let mut a = 0u64;
        for i in (0..self.n).step_by(8) {
            a = (a ^ rd8(b, p - self.n + i)).wrapping_mul(0x9E3779B97F4A7C15);
            a ^= a >> 29;
        }
        (a.wrapping_mul(0xD6E8FEB86659FD93) >> (64 - self.bits)) as usize
    }
    fn index(&mut self, b: &[u8], p: usize, find: bool) {
        if p < self.n { return }
        let s = self.slot(b, p);
        let c = self.tab[s] as usize;
        self.tab[s] = p as u32;
        if find && self.m.len < MINRUN && c != 0 && c != self.m.ptr {
            let mut l = 0;
            while l < 400 && l < c && l < p && b[c - 1 - l] == b[p - 1 - l] { l += 1 }
            if l >= self.n && l as u32 > self.m.len {
                self.m = Match { ptr: c, len: l as u32, miss: 0 };
            }
        }
    }
    fn next(&mut self, b: &[u8], got: u8) {
        if self.m.ptr == 0 { return }
        if b[self.m.ptr] == got {
            self.m.len += 1;
        } else {
            self.m.len = 0;
            self.m.miss += 1;
        }
        self.m.ptr += 1;
        if self.m.miss > 16 || self.m.ptr + 1 >= b.len() { self.m = Match::default() }
        if self.m.len > 64 { self.m.miss = 0 }
    }
    fn expect(&self, b: &[u8]) -> Option<u8> {
        (self.m.ptr != 0).then(|| b[self.m.ptr])
    }
}

// ---------- block codec ----------
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Unit { pub len: usize, pub cont: bool } // a track (or header, or junk); cont = later piece of a huge track
struct Codec<'a> {
    ac: Ac<'a>,
    midi: Midi,
    mix: Mixer,
    guess: Guesser,
    long: Finder,
    short: Finder,
    flag: Flag,
    runs: Num,
    st: Num,
}
fn hash(b: &[u8]) -> u64 {
    let (mut x, mut y) = (b.len() as u64 ^ 0x9E3779B97F4A7C15, 0x1234567u64);
    let mut f = |w: u64| {
        x = (x ^ w).wrapping_mul(0x9E3779B97F4A7C15).rotate_left(29);
        y = (y.rotate_left(17) ^ w).wrapping_mul(0xD6E8FEB86659FD93);
    };
    let c = b.chunks_exact(8);
    let mut t = [0u8; 8];
    t[..c.remainder().len()].copy_from_slice(c.remainder());
    c.for_each(|w| f(u64::from_le_bytes(w.try_into().unwrap())));
    f(u64::from_le_bytes(t));
    f(0);
    x ^ y.rotate_left(32)
}
impl<'a> Codec<'a> {
    fn new(ac: Ac<'a>) -> Self {
        Codec { runs: Num::new(), st: Num::new(), ac, midi: Midi::new(), mix: Mixer::new(), guess: Guesser::new(), long: Finder::new(LONG, 22), short: Finder::new(SHORT, 18), flag: Flag::new() }
    }
    /// At an event start, with a good match: copy the predicted event if a coded flag says so.
    fn follow(&mut self, hist: &mut [u8], p: usize, end: usize) -> usize {
        let q = self.long.m.ptr;
        let mut st = self.midi.st;
        let Some(n) = next_event(&hist[..p], q, &mut st).map(|e| e - q) else { return 0 };
        if n > end - p { return 0 }
        let hit = self.ac.out.is_some() && hist[q..q + n] == hist[p..p + n];
        let len = self.long.m.len;
        let hit = {
            let m = &mut self.midi;
            let (dz, k) = (hist[q] != 0, hist[q + n.max(2) - 2] as u32);
            let s = (st as usize & 15) << 7 | k as usize & 127;
            let (live, due) = m.due(s);
            let due = due && !dz;
            let other = self.short.tab[self.short.slot(hist, p)] as usize; // what followed last time
            let agree = if p < SHORT || other == 0 || other == q { 0 } else if hist[other..p].get(..n) == Some(&hist[q..q + n]) { 1 } else { 2 };
            let l = len.max(1).ilog2();
            let (e, pst) = (m.ev[0], st as u32);
            let note = (pst >> 4) << 3 | (live as u32) << 2 | (due as u32) << 1 | dz as u32;
            let left = [m.live, m.free][(pst >> 4 & 1) as usize][st as usize & 15].count_ones().min(6);
            let c = [
                h(&[l, self.long.m.miss.min(3)]),
                h(&[pst, e >> 16, dz as u32, agree]),
                h(&[note, e >> 20, agree, l]),
                h(&[note, k.wrapping_sub(e >> 8 & 255), (e >> 8 & 255).wrapping_sub(m.ev[1] >> 8 & 255), agree]),
                h(&[pst, k, e]),
                h(&[agree, len.min(255), note]),
                h(&[note, left, m.run[0].min(20), agree]),
                h(&[pst, k, m.run[0].min(20), self.long.m.miss.min(3)]),
            ];
            self.flag.code(&mut self.ac, hit, &c, (agree * 16 + l.min(15)) as usize, &self.mix.stretch[..])
        };
        if !hit { return 0 }
        // ponytail: deep inside long matches only some positions are indexed; the source already is
        if len < 1024 || p & 1023 < 16 { self.short.index(hist, p, false) }
        for i in 0..n {
            let b = hist[q + i];
            hist[p + i] = b;
            self.midi.step(b);
        }
        let m = &mut self.long.m;
        m.ptr += n;
        m.len = m.len.saturating_add(n as u32);
        if m.len > 64 { m.miss = 0 }
        self.short.m = Match::default();
        n
    }
    /// At an event start, deep in a match: how many bytes of whole events it goes on for. The model skips most of them.
    fn run(&mut self, hist: &mut [u8], p: usize, end: usize) -> Res<usize> {
        let q = self.long.m.ptr;
        let most = (end - p).min(self.midi.left as usize);
        let (mut n, mut seen, mut st) = (0, 0, self.midi.st); // the model goes on `seen` bytes before the end, with status `st`
        if self.ac.out.is_some() {
            let mut same = 0;
            while same + 8 <= most && rd8(hist, q + same) == rd8(hist, p + same) { same += 8 }
            while same < most && hist[q + same] == hist[p + same] { same += 1 }
            let (mut s, mut from) = (st, 0);
            while let Some(e) = next_event(&hist[..p + same], p + n, &mut s) {
                n = e - p;
                if n + TAIL <= same { (from, st) = (n, s) }
            }
            // (the last few events may not be whole)
            seen = n - from;
        }
        n = self.runs.code(&mut self.ac, n as u32) as usize;
        if n > most { return Err("bad run".into()) }
        if n > TAIL {
            seen = self.st.code(&mut self.ac, (seen as u32).wrapping_sub(TAIL as u32 - 64)).wrapping_add(TAIL as u32 - 64) as usize;
            st = self.st.code(&mut self.ac, st as u32 | 1 << 20) as u8;
            if seen == 0 || seen > n { return Err("bad run".into()) }
        } else { seen = n }
        let (mut i, d) = (0, p - q);
        while i < n {
            let k = (n - i).min(d);
            hist.copy_within(q + i..q + i + k, p + i);
            i += k;
        }
        if seen < n {
            self.midi.left -= (n - seen) as u32;
            self.midi.reset();
            self.midi.st = st;
        }
        for &b in &hist[p + n - seen..p + n] { self.midi.step(b) }
        let m = &mut self.long.m;
        *m = Match { ptr: q + n, len: m.len.saturating_add(n as u32), miss: 0 };
        self.short.m = Match::default();
        Ok(n)
    }
    /// Code hist[p..p+u.len] (decoding: fill it in).
    fn unit(&mut self, hist: &mut [u8], p: usize, u: Unit, tick: Tick) -> Res<()> {
        // Same floats either way, one is faster.
        #[cfg(target_arch = "x86_64")]
        if is_x86_feature_detected!("avx2") {
            // SAFETY: it is there.
            return unsafe { self.unit_avx2(hist, p, u, tick) };
        }
        self.unit_any::<false>(hist, p, u, tick)
    }
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    unsafe fn unit_avx2(&mut self, hist: &mut [u8], p: usize, u: Unit, tick: Tick) -> Res<()> {
        self.unit_any::<true>(hist, p, u, tick)
    }
    #[inline(always)]
    fn unit_any<const WIDE: bool>(&mut self, hist: &mut [u8], mut p: usize, u: Unit, tick: Tick) -> Res<()> {
        let end = p + u.len;
        self.midi.start(u.cont);
        let (mut told, mut ran) = (p, false);
        while p < end {
            if p - told >= 1 << 16 {
                tick((p - told) as u64);
                told = p;
            }
            let ev = self.midi.f == F::Delta && self.midi.cur == 0;
            if ev && (self.long.m.len < 1024 || p & 1023 < 16) {
                self.long.index(hist, p, true);
                if self.long.m.len < MINRUN { self.short.index(hist, p, true) }
            }
            if ev && self.long.m.len >= RUN && !ran {
                p += self.run(hist, p, end)?;
                ran = true; // and what comes now is something else
                continue;
            }
            if ev && self.long.m.len >= MINRUN && !ran {
                let n = self.follow(hist, p, end);
                if n > 0 {
                    p += n;
                    continue;
                }
            }
            ran = false;
            let mut c = self.midi.contexts();
            let (e1, e2) = (self.long.expect(hist), self.short.expect(hist));
            let q = |m: &Match| if m.ptr == 0 { 0 } else { 1 + m.len.min(15).max(m.len.min(400) / 16) };
            let f = self.midi.f as usize;
            c[9] = h(&[e1.map_or(999, |x| x as u32), q(&self.long.m), f as u32, 77]);
            c[10] = h(&[e2.map_or(999, |x| x as u32), q(&self.short.m), f as u32, 78]);
            c[11] = h(&[e1.map_or(999, |x| x as u32), e2.map_or(999, |x| x as u32), self.midi.ev[0] >> 8, f as u32]);
            let lv = |m: &Match| match (m.ptr, m.len) { (0, _) => 0, (_, 0) => 1, (_, 1..=15) => 2, _ => 3 };
            let conf = lv(&self.long.m) * 4 + lv(&self.short.m);
            let ty = (self.midi.st as usize >> 4) & 7;
            let g = self.guess.guess::<WIDE>(&c, f, conf, [e1, e2], [self.long.m.len, self.short.m.len], &self.mix.stretch);
            let mut b = None;
            if let Some(g) = &g {
                if g.p[0] > 0.5 && self.ac.bit((hist[p] == g.byte) as u32, ((g.p[0] * 65536.0) as i32 as u32).clamp(1, 65535)) != 0 { b = Some(g.byte) }
            }
            let b = b.unwrap_or_else(|| {
                let (sets, kind) = self.midi.likely();
                self.mix.byte::<WIDE>(&mut self.ac, hist[p], &c, f * 16 + conf, f * 8 + ty, e1.or(e2), sets, kind)
            });
            self.guess.learn::<WIDE>(g, &c, b);
            hist[p] = b;
            p += 1;
            self.long.next(hist, b);
            self.short.next(hist, b);
            self.midi.step(b);
            if self.ac.over > 8 { return Err("truncated block".into()) }
        }
        tick((end - told) as u64);
        Ok(())
    }
}
fn pack_block(raw: &mut [u8], units: &[Unit], fast: bool, tick: Tick) -> Res<Vec<u8>> {
    if fast { return fast::pack(raw, units, tick) }
    let mut c = Codec::new(Ac::enc());
    let mut p = 0;
    for &u in units {
        c.unit(raw, p, u, tick)?;
        p += u.len;
    }
    Ok(c.ac.finish())
}
fn unpack_block(comp: &[u8], units: &[Unit], want: Option<u64>, fast: bool, mut raw: Vec<u8>, tick: Tick) -> Res<Vec<u8>> {
    let len = units.iter().map(|u| u.len).sum();
    if fast {
        let raw = fast::unpack(comp, len, raw)?;
        tick(len as u64);
        return if want.is_none_or(|h| hash(&raw) == h) { Ok(raw) } else { Err("block checksum mismatch".into()) };
    }
    if raw.capacity() < len + BEHIND {
        raw = vec![0; len + BEHIND]; // (the system only gives the memory as it is filled)
        raw.truncate(len);
    } else {
        raw.clear();
        raw.resize(len, 0);
    }
    let mut c = Codec::new(Ac::dec(comp));
    let mut p = 0;
    for &u in units {
        c.unit(&mut raw, p, u, tick)?;
        p += u.len;
    }
    if want.is_some_and(|h| hash(&raw) != h) { return Err("block checksum mismatch".into()) }
    Ok(raw)
}

// ---------- index ----------
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Index {
    pub fast: bool,
    pub files: Vec<(String, Vec<u32>)>, // name, and the unit numbers it is made of (repeats = duplicate tracks)
    pub units: Vec<Unit>,
    pub blocks: Vec<(usize, usize, u64)>, // units in block, compressed size, hash of raw bytes
}
/// A track of a file, as `Index::tracks` lists them.
#[derive(Clone, Debug, PartialEq)]
pub struct Track {
    pub start: u64, // where its MTrk begins in the MIDI file
    pub len: u64,   // with the 8 bytes of "MTrk" and length
    pub same_as: usize, // the first track identical to it: its own number, unless it is a repeat
    pub units: std::ops::Range<usize>, // which of the file's units it is made of
}
impl Index {
    /// The tracks of file number `file`, from the index alone: nothing is decoded. A player needs to
    /// load only those whose `same_as` is themselves (see `Reader::unique`).
    pub fn tracks(&self, file: usize) -> Vec<Track> {
        let us = &self.files[file].1;
        let size = |r: std::ops::Range<usize>| us[r].iter().map(|&u| self.units[u as usize].len as u64).sum::<u64>();
        let starts: Vec<usize> = (1..us.len()).filter(|&i| !self.units[us[i] as usize].cont).collect();
        // Only a MIDI's first unit is 14 bytes (the MThd). In anything else, repeats mean nothing to a player.
        let midi = us.first().is_some_and(|&u| self.units[u as usize].len == 14);
        let mut seen = HashMap::new();
        let mut start = size(0..starts.first().copied().unwrap_or(0));
        starts.iter().enumerate().map(|(i, &s)| {
            let units = s..starts.get(i + 1).copied().unwrap_or(us.len());
            let len = size(units.clone());
            let same_as = if midi { *seen.entry(&us[units.clone()]).or_insert(i) } else { i };
            start += len;
            Track { start: start - len, len, same_as, units }
        }).collect()
    }
    /// What an archive begins with: magic, size and hash of the index, and that: varints, packed as .xz (see FORMAT.md).
    pub fn write(&self) -> Res<Vec<u8>> {
        let mut v = vec![];
        put(&mut v, self.units.len());
        for u in &self.units { put(&mut v, u.len * 2 + u.cont as usize) }
        put(&mut v, self.blocks.len());
        for b in &self.blocks {
            put(&mut v, b.0);
            put(&mut v, b.1);
            v.extend_from_slice(&b.2.to_le_bytes());
        }
        put(&mut v, self.files.len());
        let mut new = 0;
        for (name, us) in &self.files {
            put(&mut v, name.len());
            v.extend_from_slice(name.as_bytes());
            put(&mut v, us.len());
            for &u in us {
                put(&mut v, if u == new { 0 } else { u as usize + 1 });
                new += (u == new) as u32;
            }
        }
        if v.len() as u64 > INDEX { return Err("too many tracks for one archive".into()) }
        let v = fast::xz(&v[..], v.len(), 9, 0)?;
        Ok([&MAGIC[..], if self.fast { b"f" } else { b"m" }, &(v.len() as u32).to_le_bytes(), &hash(&v).to_le_bytes(), &v].concat())
    }
    fn parse(v: &[u8]) -> Res<Index> {
        let bad = "corrupt index";
        let all = unxz(v, INDEX, 80 << 20)?;
        let mut b = &all[..];
        let mut ix = Index::default();
        for _ in 0..get(&mut b)? {
            let n = get(&mut b)?;
            ix.units.push(Unit { len: n / 2, cont: n % 2 != 0 });
        }
        let mut left = ix.units.len();
        for _ in 0..get(&mut b)? {
            let (n, size) = (get(&mut b)?, get(&mut b)?);
            let (h, rest) = b.split_first_chunk().ok_or(bad)?;
            b = rest;
            ix.blocks.push((n, size, u64::from_le_bytes(*h)));
            let from = ix.units.len() - left;
            left = left.checked_sub(n).ok_or(bad)?;
            if ix.units[from..from + n].iter().map(|u| u.len as u64).sum::<u64>() > (MOST as u64) << 20 { return Err("a block is too big".into()) }
        }
        let mut new = 0;
        for _ in 0..get(&mut b)? {
            let n = get(&mut b)?;
            let (name, rest) = b.split_at_checked(n).ok_or(bad)?;
            b = rest;
            let mut us = vec![];
            for _ in 0..get(&mut b)? {
                let u = match get(&mut b)? { 0 => { new += 1; new - 1 } n => n - 1 };
                if u >= ix.units.len() { return Err(bad.into()) }
                us.push(u as u32);
            }
            // (names get printed, and a terminal obeys control characters)
            ix.files.push((std::str::from_utf8(name)?.replace(char::is_control, "_"), us));
        }
        if left != 0 { return Err(bad.into()) }
        Ok(ix)
    }
    /// unit -> (block, offset in block)
    pub fn places(&self) -> Vec<(usize, usize)> {
        let mut v = Vec::with_capacity(self.units.len());
        for (b, x) in self.blocks.iter().enumerate() {
            let mut o = 0;
            for _ in 0..x.0 {
                v.push((b, o));
                o += self.units[v.len() - 1].len;
            }
        }
        v
    }
    pub fn read(r: &mut dyn Read) -> Res<Index> {
        let mut m = [0u8; 18];
        r.read_exact(&mut m)?;
        if m[..4] != MAGIC[..4] { return Err("not a midz archive".into()) }
        if m[4] != MAGIC[4] || !matches!(m[5], b'f' | b'm') { return Err("this midz archive needs another version of midz".into()) }
        let mut v = vec![];
        Read::take(&mut *r, u32::from_le_bytes(m[6..10].try_into()?) as u64).read_to_end(&mut v)?;
        if hash(&v) != u64::from_le_bytes(m[10..18].try_into()?) { return Err("index checksum mismatch".into()) }
        Ok(Index { fast: m[5] == b'f', ..Index::parse(&v)? })
    }
}

// ---------- packing ----------
fn varlen(b: &[u8], mut p: usize) -> Option<(usize, usize)> {
    let mut v = 0usize;
    loop {
        let x = *b.get(p)?;
        p += 1;
        v = v << 7 & 0xffff_ffff | x as usize & 127;
        if x < 128 { return Some((v, p)) }
    }
}
/// End of the event starting at p, if it is complete. `st` = running status.
fn next_event(b: &[u8], p: usize, st: &mut u8) -> Option<usize> {
    let mut p = varlen(b, p)?.1;
    let x = *b.get(p)?;
    if x >= 0x80 { *st = x; p += 1 }
    p = match *st {
        0xff => { let (l, p) = varlen(b, p + 1)?; p + l }
        0xf0.. => { let (l, p) = varlen(b, p)?; p + l }
        0xc0..=0xdf => p + 1,
        _ => p + 2,
    };
    (p <= b.len()).then_some(p)
}
/// Last event boundary, walking from the start of one.
fn last_event(b: &[u8], mut p: usize, st: &mut u8) -> usize {
    loop {
        let mut s = *st;
        match next_event(b, p, &mut s) { Some(q) => { p = q; *st = s } None => return p }
    }
}
struct Packer<'s> {
    ix: Index,
    seen: HashMap<(u64, u64, usize), u32>,
    raw: Vec<u8>,
    first: usize, // first unit of the open block
    size: usize,
    send: &'s SyncSender<(usize, Vec<u8>, Vec<Unit>)>,
    tick: Tick<'s>,
}
impl Packer<'_> {
    fn add(&mut self, b: &[u8], cont: bool) -> Res<()> {
        // 128 bits from two unrelated hashes, so a false "duplicate" is not a practical concern
        let mut sip = std::hash::DefaultHasher::new();
        sip.write(b);
        let next = self.ix.units.len() as u32;
        let id = *self.seen.entry((hash(b), sip.finish(), b.len() * 2 + cont as usize)).or_insert(next);
        if id == next {
            if !self.raw.is_empty() && self.raw.len() + b.len() > self.size { self.flush()? }
            self.raw.extend_from_slice(b);
            self.ix.units.push(Unit { len: b.len(), cont });
        } else {
            (self.tick)(b.len() as u64);
        }
        self.ix.files.last_mut().unwrap().1.push(id);
        Ok(())
    }
    fn flush(&mut self) -> Res<()> {
        let us = self.ix.units[self.first..].to_vec();
        if us.is_empty() { return Ok(()) }
        self.first = self.ix.units.len();
        self.ix.blocks.push((us.len(), 0, hash(&self.raw)));
        self.send.send((self.ix.blocks.len() - 1, std::mem::take(&mut self.raw), us)).map_err(|_| "worker died".into())
    }
    fn file(&mut self, name: String, r: &mut dyn Read) -> Res<()> {
        self.ix.files.push((name, vec![]));
        let mut buf = vec![];
        loop {
            buf.clear();
            Read::take(&mut *r, 8).read_to_end(&mut buf)?;
            if buf.is_empty() { return Ok(()) }
            let mut left = if buf.len() == 8 && buf.starts_with(b"MT") { u32::from_be_bytes(buf[4..].try_into()?) as u64 } else { self.size as u64 };
            let trk = buf.starts_with(b"MTrk");
            let (mut cont, mut st) = (false, 0);
            loop {
                let want = left.min((self.size - buf.len()) as u64);
                let got = Read::take(&mut *r, want).read_to_end(&mut buf)? as u64;
                left = if got < want { 0 } else { left - got };
                if left == 0 { break }
                let s = if cont { 0 } else { 8 };
                let mut cut = if trk { last_event(&buf, s, &mut st) } else { buf.len() };
                if cut == s { cut = buf.len() } // one giant event
                self.add(&buf[..cut], cont)?;
                buf.drain(..cut);
                cont = true;
            }
            if !buf.is_empty() { self.add(&buf, cont)? }
        }
    }
}
/// Compress `files` (name, reader). `tick` adds up to their total size. The archive is small, so it is built in memory and the index goes first.
pub fn pack(files: Vec<(String, Box<dyn Read + '_>)>, out: &mut dyn Write, size: usize, threads: usize, fast: bool, tick: Tick) -> Res<Index> {
    let size = size.min(MOST << 20);
    let (send, recv) = sync_channel::<(usize, Vec<u8>, Vec<Unit>)>(1);
    let recv = Mutex::new(recv);
    let done = Mutex::new(BTreeMap::new());
    let mut ix = std::thread::scope(|s| -> Res<Index> {
        for _ in 0..threads {
            s.spawn(|| loop {
                let job = recv.lock().unwrap().recv();
                let Ok((i, mut raw, us)) = job else { return };
                let c = pack_block(&mut raw, &us, fast, tick).expect("writing to memory");
                done.lock().unwrap().insert(i, c);
            });
        }
        let send = send; // dropped on return, which stops the workers
        let mut p = Packer { ix: Index::default(), seen: HashMap::new(), raw: vec![], first: 0, size, send: &send, tick };
        for (name, mut r) in files { p.file(name, &mut *r)? }
        p.flush()?;
        Ok(p.ix)
    })?;
    let done = done.into_inner().unwrap();
    for (b, c) in ix.blocks.iter_mut().zip(done.values()) { b.1 = c.len() }
    ix.fast = fast;
    out.write_all(&ix.write()?)?;
    for c in done.values() { out.write_all(c)? }
    out.flush()?;
    Ok(ix)
}

// ---------- unpacking ----------
/// What `stream` ticks in all: the blocks it has to decode, plus the bytes it hands over.
pub fn stream_work(ix: &Index, order: &[u32]) -> u64 {
    let at = ix.places();
    let mut used = vec![false; ix.blocks.len()];
    for &u in order { used[at[u as usize].0] = true }
    let decode = ix.units.iter().zip(&at).filter(|(_, a)| used[a.0]).map(|(u, _)| u.len as u64).sum::<u64>();
    decode + order.iter().map(|&u| ix.units[u as usize].len as u64).sum::<u64>()
}
/// The memory of unpacked blocks: how much of it there is, and what can be used again. (Getting it anew
/// from the system takes longer than filling it.)
#[derive(Default)]
struct Pool { st: Mutex<Blocks>, cv: Condvar }
#[derive(Default)]
struct Blocks {
    live: usize,   // blocks in memory, or being unpacked
    passed: usize, // of those, the ones only kept for a later repeat of a track
    stop: bool,
    spare: Vec<Vec<u8>>,
}
struct Block { bytes: Vec<u8>, pool: Arc<Pool> }
impl Drop for Block {
    fn drop(&mut self) {
        let mut st = self.pool.st.lock().unwrap();
        st.live -= 1;
        st.spare.push(std::mem::take(&mut self.bytes));
        self.pool.cv.notify_all();
    }
}
/// Some bytes of an unpacked block, not copied: the block stays in memory as long as any of its pieces.
#[derive(Clone)]
pub struct Piece { block: Arc<Block>, from: usize, to: usize }
impl Piece {
    /// Without its first `n` bytes.
    pub fn skip(mut self, n: usize) -> Piece {
        self.from = (self.from + n).min(self.to);
        self
    }
    /// It and what is behind it in the block, at most `n` bytes: for whoever reads a few at once. (Up to 16 are always
    /// there: behind the last one are zeros.)
    pub fn and_behind(&self, n: usize) -> &[u8] { &self.block.bytes[self.from..(self.to + n).min(self.block.bytes.len())] }
}
impl std::ops::Deref for Piece {
    type Target = [u8];
    fn deref(&self) -> &[u8] { &self.block.bytes[self.from..self.to] }
}

type Decoded = Result<Arc<Block>, String>;
#[derive(Default)]
struct Ready {
    blocks: HashMap<usize, Decoded>, // unpacked and still needed
    far: usize, // the furthest one asked for
    n: usize,   // the last unit asked for
    packed: HashMap<usize, Vec<u8>>, // those needed again after a later one, as they were in the archive
}
/// Units on their way out of an archive: threads run `work`, and `take` gives the units in order.
struct Flow {
    ix: Index,
    order: Vec<u32>,
    at: Vec<(usize, usize)>,
    last: Vec<usize>,  // 1 + last position in `order` needing the block
    start: Vec<usize>, // first unit of each block
    most: usize,       // blocks in memory
    check: bool,       // compare each block with its hash even if its .xz has a checksum
    again: Vec<Vec<usize>>, // where in `order` it is needed, if that is after a later one
    kept: u64,
    ready: Mutex<Ready>,
    cv: Condvar,
    pool: Arc<Pool>,
}
impl Flow {
    fn new(ix: Index, order: Vec<u32>, threads: usize, check: bool, kept: u64) -> Flow {
        let at = ix.places();
        let mut last = vec![0; ix.blocks.len()];
        let (mut again, mut far) = (vec![vec![]; ix.blocks.len()], 0);
        for (i, &u) in order.iter().enumerate() {
            let b = at[u as usize].0;
            last[b] = i + 1;
            if b < far { again[b].push(i) }
            far = far.max(b);
        }
        let mut start = vec![0];
        for b in &ix.blocks { start.push(start.last().unwrap() + b.0) }
        // Small blocks take long, some much longer than others: one more keeps the threads busy.
        let most = threads.max(1) + !ix.fast as usize;
        // (what one can take: fast, twice as much as comes out is in its .xz, and that needs as much again)
        let big = start.windows(2).map(|w| ix.units[w[0]..w[1]].iter().map(|u| u.len as u64).sum::<u64>()).max().unwrap_or(0);
        let need = if ix.fast { big * 5 } else { big + (100 << 20) };
        let most = most.min((ROOM / need.max(1)).max(1) as usize);
        Flow { ix, order, at, last, start, most, check, again, kept, ready: Mutex::default(), cv: Condvar::new(), pool: Arc::default() }
    }
    fn work(&self, src: &Mutex<(impl Read, usize)>, tick: Tick) {
        loop {
            let mut g = src.lock().unwrap();
            let (i, comp) = loop {
                let i = g.1;
                if i == self.ix.blocks.len() { return }
                g.1 += 1;
                let mut comp = vec![];
                let e = Read::take(&mut g.0, self.ix.blocks[i].1 as u64).read_to_end(&mut comp);
                if self.last[i] > 0 { break (i, e.map(|_| comp)) }
            };
            let block = {
                let mut st = self.pool.st.lock().unwrap();
                while !st.stop && st.live >= self.most + st.passed { st = self.pool.cv.wait(st).unwrap() }
                if st.stop { return }
                st.live += 1;
                Block { bytes: st.spare.pop().unwrap_or_default(), pool: self.pool.clone() }
            };
            drop(g);
            let (d, comp) = match comp { Ok(c) => (self.unpack(i, &c, block, tick), c), Err(e) => (Err(e.to_string()), vec![]) };
            let mut ready = self.ready.lock().unwrap();
            ready.blocks.insert(i, d);
            if !self.again[i].is_empty() { ready.packed.insert(i, comp); }
            // (whoever waits for a later one may already have gone past)
            if i < ready.far { self.passed(&mut ready) }
            self.cv.notify_all();
        }
    }
    /// Block `i`, whose packed bytes are `c`.
    fn unpack(&self, i: usize, c: &[u8], mut block: Block, tick: Tick) -> Decoded {
        // byte 7 of an .xz names its checksum, 0 = none
        let want = (self.check || !self.ix.fast || c.get(7) == Some(&0)).then_some(self.ix.blocks[i].2);
        let units = &self.ix.units[self.start[i]..self.start[i + 1]];
        block.bytes = unpack_block(c, units, want, self.ix.fast, std::mem::take(&mut block.bytes), tick).map_err(|e| format!("block {i}: {e}"))?;
        block.bytes.extend([0; BEHIND]);
        Ok(Arc::new(block))
    }
    /// See which blocks are only kept until they are needed again. If that is too much memory, those needed the
    /// furthest from now are dropped.
    fn passed(&self, ready: &mut Ready) {
        let mut old: Vec<_> = ready.blocks.iter().filter(|(b, _)| **b < ready.far).filter_map(|(&b, d)| Some((0, b, d.as_ref().ok()?.bytes.len() as u64))).collect();
        let (mut sum, mut count) = (old.iter().map(|o| o.2).sum::<u64>(), old.len());
        if sum > self.kept {
            let now = self.at[self.order[ready.n] as usize].0;
            // (0: not needed any more)
            for o in &mut old { o.0 = { let a = &self.again[o.1]; a.get(a.partition_point(|i| *i <= ready.n)).map_or(0, |i| *i) } }
            old.sort_unstable();
            for &(_, b, len) in old.iter().rev() {
                if sum <= self.kept { break }
                if b == now || !ready.packed.contains_key(&b) { continue }
                ready.blocks.remove(&b);
                (sum, count) = (sum - len, count - 1);
            }
        }
        self.pool.st.lock().unwrap().passed = count;
        self.pool.cv.notify_all();
    }
    /// Unit `order[n]`; `n` counts up. Pieces that the caller keeps count as blocks in memory, so one
    /// who keeps all of them waits forever.
    fn take(&self, n: usize) -> Res<Piece> {
        let u = self.order[n] as usize;
        let (b, from) = self.at[u];
        let mut ready = self.ready.lock().unwrap();
        ready.n = n;
        if b > ready.far {
            ready.far = b;
            self.passed(&mut ready);
        }
        while !ready.blocks.contains_key(&b) {
            // it was dropped, or isn't there yet
            let Some(c) = ready.packed.remove(&b) else { ready = self.cv.wait(ready).unwrap(); continue };
            drop(ready);
            let block = {
                let mut st = self.pool.st.lock().unwrap();
                st.live += 1;
                Block { bytes: st.spare.pop().unwrap_or_default(), pool: self.pool.clone() }
            };
            let d = self.unpack(b, &c, block, &|_| ());
            ready = self.ready.lock().unwrap();
            ready.blocks.insert(b, d);
            ready.packed.insert(b, c);
            self.passed(&mut ready);
        }
        let block = ready.blocks[&b].clone()?;
        if self.last[b] == n + 1 {
            ready.blocks.remove(&b);
            ready.packed.remove(&b);
            if b < ready.far { self.passed(&mut ready) }
        }
        Ok(Piece { block, from, to: from + self.ix.units[u].len })
    }
    fn stop(&self) {
        self.pool.st.lock().unwrap().stop = true;
        self.pool.cv.notify_all();
    }
}
/// Hand the raw bytes of each unit in `order` to `sink`, in order, decoding blocks in parallel ahead of it.
/// At most `threads` blocks are in memory (one more if not `fast`, fewer if they are huge), besides those a later repeat
/// of a track needs.
/// `tick` adds up to `stream_work`. Reads `r` strictly forwards, so it may be a pipe or a socket.
pub fn stream(ix: &Index, r: &mut (dyn Read + Send), order: &[u32], threads: usize, tick: Tick, mut sink: impl FnMut(&[u8]) -> Res<()>) -> Res<()> {
    let flow = Flow::new(ix.clone(), order.to_vec(), threads, true, KEPT);
    let src = Mutex::new((r, 0));
    std::thread::scope(|s| {
        for _ in 0..threads { s.spawn(|| flow.work(&src, tick)); }
        let e = (0..order.len()).try_for_each(|n| {
            let piece = flow.take(n)?;
            sink(&piece)?;
            tick(piece.len() as u64);
            Ok(())
        });
        flow.stop();
        e
    })
}

/// The raw bytes of one archived file, decoded in parallel in the background: as a plain `Read`, or
/// without copying them, with `unit`. `len` = how many it gives.
pub struct Reader { flow: Arc<Flow>, n: usize, now: Option<Piece>, pub len: u64 }
impl Reader {
    /// `file` = which of `Index::files`.
    pub fn new(mut r: impl Read + Send + 'static, file: usize, threads: usize) -> Res<Reader> {
        let ix = Index::read(&mut r)?;
        let order = ix.files.get(file).ok_or("no such file")?.1.clone();
        Ok(Self::start(r, ix, order, threads))
    }
    /// The same without the tracks that repeat an earlier one: the header, then each track that is its
    /// own `same_as` in the list returned, in order.
    pub fn unique(mut r: impl Read + Send + 'static, file: usize, threads: usize) -> Res<(Reader, Vec<Track>)> {
        let ix = Index::read(&mut r)?;
        let us = &ix.files.get(file).ok_or("no such file")?.1;
        let tracks = ix.tracks(file);
        let mut order = us[..tracks.first().map_or(us.len(), |t| t.units.start)].to_vec();
        for (i, t) in tracks.iter().enumerate() {
            if t.same_as == i { order.extend(&us[t.units.clone()]) }
        }
        Ok((Self::start(r, ix, order, threads), tracks))
    }
    fn start(r: impl Read + Send + 'static, ix: Index, order: Vec<u32>, threads: usize) -> Reader {
        let len = order.iter().map(|&u| ix.units[u as usize].len as u64).sum();
        let flow = Arc::new(Flow::new(ix, order, threads, false, KEPT / 4));
        let src = Arc::new(Mutex::new((r, 0)));
        for _ in 0..threads.max(1) {
            let (flow, src) = (flow.clone(), src.clone());
            std::thread::spawn(move || flow.work(&src, &|_| ()));
        }
        Reader { flow, n: 0, now: None, len }
    }
    /// The next unit (see `Track::units`), or what `read` left of it; `None` at the end. It can go to
    /// another thread. Only `threads` blocks are unpacked at a time: the next unit may have to wait until
    /// all pieces of an earlier block are dropped, so whoever asks for it must not hold on to any.
    pub fn unit(&mut self) -> Res<Option<Piece>> {
        if let Some(p) = self.now.take() { return Ok(Some(p)) }
        if self.n == self.flow.order.len() { return Ok(None) }
        self.n += 1;
        self.flow.take(self.n - 1).map(Some)
    }
}
impl Drop for Reader {
    fn drop(&mut self) { self.flow.stop() }
}
impl Read for Reader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() { return Ok(0) }
        let p = loop {
            match self.unit().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))? {
                Some(p) if p.is_empty() => (),
                Some(p) => break p,
                None => return Ok(0),
            }
        };
        let n = out.len().min(p.len());
        out[..n].copy_from_slice(&p[..n]);
        if n < p.len() { self.now = Some(p.skip(n)) }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;
    fn trip(files: &[Vec<u8>], fast: bool) -> usize {
        let v = files.iter().enumerate().map(|(i, f)| (format!("{i}"), Box::new(&f[..]) as Box<dyn Read>)).collect();
        let mut arc = vec![];
        let ticks = std::sync::atomic::AtomicU64::new(0);
        let ix = pack(v, &mut arc, 1 << 20, 4, fast, &|n| { ticks.fetch_add(n, Relaxed); }).unwrap();
        assert_eq!(ticks.swap(0, Relaxed), files.iter().map(|f| f.len() as u64).sum::<u64>());
        let get = |arc: &[u8]| -> Res<Vec<Vec<u8>>> {
            let mut r = arc;
            let got = Index::read(&mut r)?;
            assert_eq!(got, ix);
            got.files.iter().map(|f| {
                let (mut v, mut r) = (vec![], r);
                ticks.store(0, Relaxed);
                stream(&got, &mut r, &f.1, 4, &|n| { ticks.fetch_add(n, Relaxed); }, |b| Ok(v.extend_from_slice(b)))?;
                assert_eq!(ticks.load(Relaxed), stream_work(&got, &f.1));
                Ok(v)
            }).collect()
        };
        assert!(get(&arc).unwrap() == files);
        for (i, f) in files.iter().enumerate() {
            let mut v = vec![];
            let mut r = Reader::new(io::Cursor::new(arc.clone()), i, 3).unwrap();
            assert_eq!(r.len, f.len() as u64);
            r.read_to_end(&mut v).unwrap();
            assert!(v == *f);
            // the unique tracks and the list make the file again
            let (mut r, tracks) = Reader::unique(io::Cursor::new(arc.clone()), i, 3).unwrap();
            v.clear();
            assert_eq!(r.read_to_end(&mut v).unwrap() as u64, r.len);
            let mut at = tracks.first().map_or(f.len() as u64, |t| t.start);
            let (mut full, mut from) = (v[..at as usize].to_vec(), vec![]);
            for (n, t) in tracks.iter().enumerate() {
                assert_eq!(t.start, full.len() as u64);
                from.push(if t.same_as == n { at } else { from[t.same_as] });
                if t.same_as == n { at += t.len }
                full.extend_from_slice(&v[from[n] as usize..(from[n] + t.len) as usize]);
            }
            assert!(full == *f && at == v.len() as u64);
        }
        // in the MIDI, the third track is the first again
        assert_eq!(ix.tracks(0).iter().map(|t| t.same_as).collect::<Vec<_>>(), [0, 1, 0]);
        // damage must be reported, not silently accepted
        assert!(get(&arc[..arc.len() - arc.len() / 4]).is_err());
        let mid = arc.len() / 2;
        arc[mid] ^= 4;
        assert!(get(&arc).is_err());
        let read = |i| Reader::new(io::Cursor::new(arc.clone()), i, 2)?.read_to_end(&mut vec![]).map_err(|e| e.into());
        assert!((0..files.len()).any(|i| -> bool { let r: Res<usize> = read(i); r.is_err() }));
        arc.len()
    }
    #[test]
    fn round_trips() {
        let mut r = 1u64;
        let mut rnd = move || { r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (r >> 33) as usize };
        let noise: Vec<u8> = (0..50_000).map(|_| rnd() as u8).collect();
        let mut trk = vec![];
        for i in 0..5000 {
            trk.extend([0, 0x90, 40 + (i % 50) as u8, 100, 0x83, 0x60, 0x80, 40 + (i % 50) as u8, 64, 0, 41, 0]);
            if rnd() % 40 == 0 { trk.extend([0, 0xff, 1, 2, b'h', b'i', 0, 0xc0, 5, 0, 0xf0, 2, 1, 0xf7]) }
        }
        let mk = |t: &[u8]| [b"MTrk", &(t.len() as u32).to_be_bytes()[..], t].concat();
        let head = b"MThd\0\0\0\x06\0\x01\0\x03\x03\xc0".to_vec();
        let midi = [head.clone(), mk(&trk), mk(&trk[..30_000]), mk(&trk)].concat();
        let mut broken = midi.clone();
        for _ in 0..500 { let i = rnd() % broken.len(); broken[i] = rnd() as u8 }
        let big = mk(&trk.iter().copied().cycle().take(5 << 20).collect::<Vec<_>>()); // several blocks
        let cut_off = [head.clone(), mk(&[0x40, 0x90, 60, 1, 0x3d, 0xf0]), mk(&[0, 0xff]), mk(&[1, 0xff, 1, 9, 9]), mk(&[0x81])].concat();
        let all = [midi.clone(), vec![], vec![7], cut_off, noise, broken, midi[..midi.len() - 77].to_vec(), big, midi];
        for fast in [false, true] {
            let n = trip(&all, fast);
            assert!(n < 80_000, "{n}");
        }
    }
    /// The plain steps and the AVX2 ones must give the same floats, or archives would depend on the CPU.
    #[test]
    #[cfg(target_arch = "x86_64")]
    fn same_floats_without_avx2() {
        if !is_x86_feature_detected!("avx2") { return }
        let mut r = 1u64;
        let mut rnd = move || { r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (r >> 32) as u32 };
        let m = Mixer::new();
        let (mut w, mut w2) = ([0.15; NIN], [0.15; NIN]);
        let mut v: [u32; 16] = std::array::from_fn(|_| rnd() & !1023);
        for i in 0..200_000 {
            if i % 50 == 0 { v = std::array::from_fn(|_| rnd() & !(1023 - (rnd() & 255))) }
            let (e, to) = ((rnd() % 3) as f32 - 1.0, (rnd() % 2) as f32);
            let a = guess_plain(&v, e, &m.stretch, &w, &w2);
            // SAFETY: AVX2 is there.
            let b = unsafe { wide::guess(&v, e, &m.stretch, &w, &w2) };
            let bits = |x: &(Row, [f32; 3])| x.0.iter().chain(&x.1).map(|f| f.to_bits()).collect::<Vec<_>>();
            assert_eq!(bits(&a), bits(&b), "{i}");
            let g = [(to - a.1[1]) * 0.02, (to - a.1[2]) * 0.01];
            let (mut v_, mut w_, mut w2_) = (v, w, w2);
            learn_plain(&mut v, to * 4194303.0, &a.0, &mut w, &mut w2, g);
            unsafe { wide::learn(&mut v_, to * 4194303.0, &a.0, &mut w_, &mut w2_, g) }
            assert!(v == v_ && w == w_ && w2 == w2_, "{i}");
        }
    }

    /// Max mode packs to the very same bytes on every machine, or an archive from one couldn't be unpacked on another.
    /// (If this fails because the model was changed on purpose, older archives can't be read any more: that needs a
    /// new version, see `MAGIC`.)
    #[test]
    fn same_bytes_on_every_machine() {
        let mut rnd = random(3);
        let mut trks: Vec<Vec<u8>> = vec![];
        for kind in 0..8 {
            let (mut t, mut key) = (vec![], 60);
            for i in 0..12_000 {
                let on = 0x90 | kind as u8;
                match kind {
                    0 => t.extend([(i % 3) as u8, on, 30 + (i * 7 % 60) as u8, 100 - (i % 40) as u8]), // regular,
                    1 => { key = (key + rnd(5) + 126) % 128; t.extend([rnd(4) as u8, on, key as u8, (rnd(2) * 80) as u8]) } // wandering,
                    2 => t.extend([0x81, rnd(128) as u8, 0x80 | rnd(64) as u8, rnd(128) as u8, rnd(128) as u8].iter().map(|b| if *b >= 0xc0 { 0x90 } else { *b })), // random,
                    3 => { if i % 500 == 0 { t.push(0); t.push(on) } else { t.push(0) } t.extend([(i % 128) as u8, (i / 100 % 128) as u8]) } // without status bytes,
                    4 => t.extend([0, 0xe4, rnd(3) as u8, (i % 128) as u8, 0, 0xc4, rnd(9) as u8, 0, 0xff, 1, 2, b'a', rnd(256) as u8]), // other events,
                    5 => t.push(rnd(256) as u8), // nonsense,
                    _ => { let (from, n) = (rnd(trks[1].len() - 21_000) & !3, 40 << rnd(10)); t.extend_from_slice(&trks[1][8 + from..8 + from + n]); if t.len() > 200_000 { break } } // repeats
                }
            }
            trks.push([b"MTrk", &(t.len() as u32).to_be_bytes()[..], &t].concat());
        }
        let midi = [&b"MThd\0\0\0\x06\0\x01\0\x08\x03\xc0"[..], &trks.concat()].concat();
        let mut arc = vec![];
        let ix = pack(vec![("a".into(), Box::new(&midi[..]) as Box<dyn Read>)], &mut arc, 1 << 20, 1, false, &|_| ()).unwrap();
        let blocks = &arc[arc.len() - ix.blocks.iter().map(|b| b.1).sum::<usize>()..];
        println!("{} bytes, {} packed", midi.len(), blocks.len());
        assert_eq!((hash(&midi), hash(blocks)), (4232578996147553302, 13329833038790701753));
    }

    /// Fails if `f` takes suspiciously long: threads that wait for each other wait forever.
    fn soon(round: u64, f: impl FnOnce() + Send + 'static) {
        let (done, wait) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || { f(); let _ = done.send(()); });
        assert!(wait.recv_timeout(std::time::Duration::from_secs(60)) != Err(std::sync::mpsc::RecvTimeoutError::Timeout), "round {round} hangs");
        t.join().unwrap();
    }
    fn random(seed: u64) -> impl FnMut(usize) -> usize {
        let mut r = seed;
        move |n| { r = r.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (r >> 33) as usize % n }
    }
    /// An archive of a few files that have tracks in common, in many blocks, and the files.
    fn sample(fast: bool, rnd: &mut impl FnMut(usize) -> usize) -> (Vec<u8>, Vec<Vec<u8>>) {
        let trks: Vec<Vec<u8>> = (0..12).map(|i| {
            let t: Vec<u8> = (0..500 + rnd(3000)).flat_map(|k| [(k % 7) as u8, 0x90 | i, rnd(128) as u8, rnd(2) as u8 * 90]).collect();
            [b"MTrk", &(t.len() as u32).to_be_bytes()[..], &t].concat()
        }).collect();
        let files: Vec<Vec<u8>> = (0..4).map(|_| {
            let ts: Vec<_> = (0..rnd(9)).map(|_| &trks[rnd(12)][..]).collect();
            [&[b"MThd\0\0\0\x06\0\x01\0", &[ts.len() as u8][..], b"\x03\xc0"].concat()[..], &ts.concat()].concat()
        }).collect();
        let mut arc = vec![];
        pack(files.iter().map(|f| ("x".into(), Box::new(&f[..]) as Box<dyn Read>)).collect(), &mut arc, 10_000, 4, fast, &|_| ()).unwrap();
        (arc, files)
    }

    /// Blocks are needed in any order, over and over, and more of them than are kept.
    #[test]
    fn units_in_any_order() {
        for round in 0..60 { soon(round, move || {
            let mut rnd = random(round);
            let (arc, files) = sample(round % 10 > 0, &mut rnd);
            let ix = Index::read(&mut &arc[..]).unwrap();
            let blocks = &arc[arc.len() - ix.blocks.iter().map(|b| b.1).sum::<usize>()..];
            let (mut all, mut order) = (vec![], (0..ix.units.len() as u32).collect::<Vec<_>>());
            stream(&ix, &mut &blocks[..], &order, 3, &|_| (), |b| Ok(all.push(b.to_vec()))).unwrap();
            order = (0..rnd(200)).map(|_| rnd(ix.units.len()) as u32).collect();
            let mut n = 0;
            stream(&ix, &mut &blocks[..], &order, 1 + rnd(4), &|_| (), |b| { assert!(b == all[order[n] as usize]); n += 1; Ok(()) }).unwrap();
            assert_eq!(n, order.len());
            for (i, f) in files.iter().enumerate() {
                let mut v = vec![];
                Reader::new(io::Cursor::new(arc.clone()), i, 1 + rnd(3)).unwrap().read_to_end(&mut v).unwrap();
                assert!(v == *f);
            }
        }) }
    }

    /// What claims too much is refused before it gets any memory.
    #[test]
    fn huge_claims() {
        let ix = |len: usize, n: usize| Index { fast: true, files: vec![("a".into(), (0..n as u32).collect())], units: vec![Unit { len, cont: false }; n], blocks: vec![(1, 0, 0); n] };
        let read = |ix: Index| Index::read(&mut &ix.write().unwrap()[..]);
        assert!(read(ix(MOST << 20, 9)).is_ok());
        assert!(read(ix((MOST << 20) + 1, 1)).is_err());
        assert!(read(Index { blocks: vec![(2, 0, 0)], ..ix(MOST << 19, 2) }).is_ok());
        assert!(read(Index { blocks: vec![(3, 0, 0)], ..ix(MOST << 19, 3) }).is_err());
        assert!(ix(1, 6 << 20).write().is_err());
        assert_eq!(Flow::new(ix(MOST << 20, 9), vec![0], 20, true, 0).most, 1);
        assert_eq!(Flow::new(ix(BLOCK << 20, 9), vec![0], 8, true, 0).most, 8);
        let zeros = fast::xz(&vec![0; 1 << 20][..], 1 << 20, 0, 0).unwrap();
        assert!(unxz(&zeros, 1 << 20, 2 << 20).is_ok() && unxz(&zeros, (1 << 20) - 1, 2 << 20).is_err() && unxz(&zeros, 1 << 20, 1 << 20).is_err());
        // whoever writes an index may have used xz -9, which takes 64 MB
        let with_9 = |v: &[u8]| { let mut o = vec![]; liblzma::read::XzEncoder::new(v, 9).read_to_end(&mut o).unwrap(); o };
        assert!(Index::parse(&with_9(&unxz(&ix(1, 1).write().unwrap()[18..], INDEX, !0).unwrap())).is_ok());
        // names are printed
        let named = |n: &str| Index { files: vec![(n.into(), vec![0])], ..ix(1, 1) };
        assert_eq!(read(named("a\x1b[2J\n.mid")).unwrap().files[0].0, "a_[2J_.mid");
    }

    /// Archives with nonsense inside, whose checksums are right: an error or some bytes, but no panic, and it ends.
    #[test]
    fn damaged_but_checksums_fit() {
        for round in 0..std::env::var("FUZZ").map_or(16, |n| n.parse().unwrap()) { soon(round, move || {
            let mut rnd = random(round);
            let fast = round % 8 > 0;
            let (arc, _) = sample(fast, &mut rnd);
            let ix = Index::read(&mut &arc[..]).unwrap();
            let good = arc[arc.len() - ix.blocks.iter().map(|b| b.1).sum::<usize>()..].to_vec();
            for _ in 0..if fast { 30 } else { 3 } {
                let (mut bad, mut blocks) = (ix.clone(), good.clone());
                for _ in 0..rnd(4) {
                    let (u, b, f) = (rnd(ix.units.len()), rnd(ix.blocks.len()), rnd(ix.files.len()));
                    match rnd(8) {
                        0 => bad.units[u].cont ^= true,
                        1 => bad.units[u].len = [0, 1, 13, 14, 22, 5000, 1 << 24][rnd(7)],
                        2 => bad.blocks[b].0 = rnd(5),
                        3 => bad.blocks[b].1 = rnd(9000),
                        4 => bad.files[f].1 = (0..rnd(30)).map(|_| rnd(ix.units.len()) as u32).collect(),
                        5 => bad.blocks.swap(b, 0),
                        6 => bad.units.swap(u, 0),
                        _ => { let i = rnd(blocks.len()); blocks[i] = rnd(256) as u8 }
                    }
                }
                let mut start = bad.write().unwrap();
                if rnd(4) == 0 {
                    let mut v = unxz(&start[18..], INDEX, !0).unwrap();
                    for _ in 0..1 + rnd(3) { let i = rnd(v.len()); v[i] = rnd(256) as u8 }
                    let v = fast::xz(&v[..], v.len(), 0, 0).unwrap();
                    start = [&start[..6], &(v.len() as u32).to_le_bytes(), &hash(&v).to_le_bytes(), &v].concat();
                }
                let arc = [start, blocks].concat();
                let Ok(ix) = Index::read(&mut &arc[..]) else { continue };
                for i in 0..ix.files.len() {
                    if ix.files[i].1.iter().map(|&u| ix.units[u as usize].len).sum::<usize>() > 1 << 26 { continue }
                    ix.tracks(i);
                    let _ = Reader::new(io::Cursor::new(arc.clone()), i, 1 + rnd(3)).unwrap().read_to_end(&mut vec![]);
                    let (mut r, _) = Reader::unique(io::Cursor::new(arc.clone()), i, 1 + rnd(3)).unwrap();
                    while let Ok(Some(p)) = r.unit() { assert!(p.and_behind(16).starts_with(&p)) }
                }
            }
        }) }
    }
}
