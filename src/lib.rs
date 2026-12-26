//! midz: compressed archive format for (black) MIDIs. Multithreaded, seekable and streamable.
//!
//!   "MIDZ", '3' (fast) or '4' (small), u32 index size, u64 index hash, index, blocks...
//!   FORMAT.md has the details, for whoever wants to write their own reader.
//!   ('2' and '1' were the same with another index. They are still read.)
//!
//! The index lists every file's tracks, their sizes, and which block they sit in; track starts are the
//! running sums. Identical tracks are stored once. Blocks decode independently of each other.
//! Fast blocks are described in fast.rs. A small one is [run of the predicted match, any length] + context-mixed literals. The MIDI parser only
//! supplies *predictions*, so any input round-trips, valid MIDI or not.
use std::collections::{BTreeMap, HashMap};
use std::hash::Hasher;
use std::io::{self, Read, Write};
use std::sync::mpsc::{sync_channel, SyncSender};
use std::sync::{Arc, Condvar, Mutex};

mod fast;
use fast::{get, put};

/// Called from any thread with a number of raw bytes just dealt with.
pub type Tick<'a> = &'a (dyn Fn(u64) + Sync);
pub type Res<T> = Result<T, Box<dyn std::error::Error>>;
pub const MAGIC: &[u8; 4] = b"MIDZ"; // then '3' = fast (LZMA2), '4' = small (context mixing)
pub const BLOCK: usize = 64; // default MiB of raw MIDI per block; bigger = smaller archive, less parallel
const MINRUN: u32 = 12; // matched bytes needed before we bother coding a run
const LONG: usize = 24; // bytes hashed by the long / short match finders
const SHORT: usize = 8;
const NCTX: usize = 16;
const NSET: usize = 5; // contexts made from the candidate sets
const NT: usize = NCTX + NSET;
const NIN: usize = NT * 2 + 4;
const SLOTBITS: u32 = 22;

// ---------- arithmetic coder; one `bit()` both encodes and decodes ----------
struct Ac<'a> {
    lo: u32,
    hi: u32,
    x: u32,
    out: Option<Box<dyn Write + 'a>>, // Some = encoding
    inp: Option<Box<dyn Read + 'a>>,
    over: u32,
    err: Option<io::Error>,
}
impl<'a> Ac<'a> {
    fn enc(w: impl Write + 'a) -> Self {
        Ac { lo: 0, hi: !0, x: 0, out: Some(Box::new(w)), inp: None, over: 0, err: None }
    }
    fn dec(r: impl Read + 'a) -> Self {
        let mut a = Ac { lo: 0, hi: !0, x: 0, out: None, inp: Some(Box::new(r)), over: 0, err: None };
        for _ in 0..4 {
            a.x = a.x << 8 | a.next();
        }
        a
    }
    fn next(&mut self) -> u32 {
        let mut b = [0u8];
        if self.inp.as_mut().unwrap().read_exact(&mut b).is_err() {
            self.over += 1;
        }
        b[0] as u32
    }
    /// p = P(bit==1) in 1..65535 / 65536
    #[inline]
    fn bit(&mut self, b: u32, p: u32) -> u32 {
        let mid = self.lo + ((self.hi - self.lo) as u64 * p as u64 >> 16) as u32;
        let b = if self.out.is_some() { b } else { (self.x <= mid) as u32 };
        if b != 0 { self.hi = mid } else { self.lo = mid + 1 }
        while (self.lo ^ self.hi) >> 24 == 0 {
            if let Some(w) = self.out.as_mut() {
                if let Err(e) = w.write_all(&[(self.hi >> 24) as u8]) {
                    self.err.get_or_insert(e);
                }
            } else {
                self.x = self.x << 8 | self.next();
            }
            self.lo <<= 8;
            self.hi = self.hi << 8 | 255;
        }
        b
    }
    fn flat(&mut self, n: u32) -> u64 {
        (0..n).fold(0, |r, _| r << 1 | self.bit(0, 32768) as u64)
    }
    fn finish(mut self) -> Res<()> {
        let mut w = self.out.take().unwrap();
        w.write_all(&self.lo.wrapping_add(1).max(self.lo).to_be_bytes())?;
        w.flush()?;
        self.err.map_or(Ok(()), |e| Err(e.into()))
    }
}
/// Adaptive-bit number coder (Elias-gamma shaped). Only the old index uses it.
struct Num(Vec<u16>);
impl Num {
    fn new() -> Self {
        Num(vec![32768; 64 * 4 + 64 * 64])
    }
    fn b(&mut self, ac: &mut Ac, i: usize) -> u32 {
        let p = &mut self.0[i];
        let b = ac.bit(0, (*p as u32).clamp(32, 65503));
        if b != 0 { *p += (65535 - *p) >> 4 } else { *p -= *p >> 4 }
        b
    }
    fn read(&mut self, ac: &mut Ac) -> u32 {
        let mut n = 1usize;
        for _ in 0..6 {
            n = n << 1 | self.b(ac, n) as usize;
        }
        let nb = n & 63;
        let mut r = 1u64;
        for i in (0..nb).rev() {
            // top 3 mantissa bits get full context, the rest only their position
            let c = if nb - i <= 3 { r as usize } else { 8 + i };
            r = r << 1 | self.b(ac, 256 + nb * 64 + c) as u64;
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
    freed: Vec<u32>,    // when it was last released
    due: Vec<u8>,       // sounding, and as old now as this key's previous note got
    due_at: u32,        // tick `due` was computed for
    chn: [[u16; 3]; 16], // per channel: sounding, released this tick, due
    sets: [[u16; 512]; 3], // candidate sets as binary trees of counts
    ctl: Vec<u8>,
    a: Note, b: Note, c: Note,
}
impl Midi {
    fn new() -> Self {
        let mut m = Midi { f: F::Hdr, hdr: 0, hn: 0, left: 0, dlen: 0, delta: 0, st: 0, d1: 0, ev: [0; 8], dl: [0; 4],
            nzd: [0; 2], cur: 0, now: 0, notes: vec![Note { dead: true, ..Default::default() }; NR], seq: 1, head: vec![0; 2048],
            tail: vec![0; 2048], oldest: 1, lastoff: 0, dur: 0, dir: 0, run: [0; 2], keyvel: vec![0; 4096], lastdur: vec![0; 2048], freed: vec![!0; 2048], due: vec![0; 2048], due_at: !0, chn: [[0; 3]; 16], sets: [[0; 512]; 3], ctl: vec![0; 32768],
            a: Note::default(), b: Note::default(), c: Note::default() };
        m.reset();
        m
    }
    fn reset(&mut self) {
        self.now = 0;
        self.head.fill(0);
        self.freed.fill(!0);
        self.chn = [[0; 3]; 16];
        self.due_at = !0;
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
            let c = &mut self.chn[k >> 7];
            c[0] = c[0].saturating_add(1);
            if self.freed[k] == self.now { self.freed[k] = !0; c[1] = c[1].saturating_sub(1) }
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
                let c = &mut self.chn[k >> 7];
                c[0] = c[0].saturating_sub(1);
                if self.freed[k] != self.now { self.freed[k] = self.now; c[1] = c[1].saturating_add(1) }
                if self.due_at == self.now && self.due[k] != 0 {
                    self.due[k] = 0;
                    c[2] = c[2].saturating_sub(1);
                }
            } else {
                self.head[k] = 0;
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
                    if self.delta != 0 { self.chn.iter_mut().for_each(|c| c[1] = 0) }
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
    fn find_due(&mut self) {
        if self.due_at == self.now { return }
        self.due_at = self.now;
        for ch in 0..16 {
            let mut n = 0;
            for k in ch * 128..ch * 128 + 128 {
                let s = self.head[k];
                let d = s != 0 && self.alive(s) && self.now.wrapping_sub(self.notes[s as usize % NR].tick) == self.lastdur[k];
                self.due[k] = d as u8;
                n += d as u16;
            }
            self.chn[ch][2] = n;
        }
    }
    /// Which values could this byte plausibly take? Only for status and key bytes of notes.
    fn candidates(&mut self) -> bool {
        let t = self.st >> 4;
        if self.f == F::Status {
            self.find_due();
            for s in &mut self.sets { s.fill(0) }
            for (c, n) in self.chn.iter().enumerate() {
                self.sets[0][256 + 0x80 + c] = n[0].min(100);
                self.sets[1][256 + 0x90 + c] = n[1].min(100);
                self.sets[2][256 + 0x80 + c] = n[2].min(100);
            }
        } else if self.f == F::D1 && (t == 8 || t == 9) {
            self.find_due();
            let base = (self.st as usize & 15) << 7;
            let lt = self.notes[self.lastoff as usize % NR].tick;
            let lon = self.notes[(self.seq - 1) as usize % NR].tick;
            for k in 0..128 {
                let s = self.head[base + k];
                let live = s != 0 && self.alive(s);
                let tick = self.notes[s as usize % NR].tick;
                let v = if t == 8 {
                    [live, live && tick == lt, self.due[base + k] != 0]
                } else {
                    [self.freed[base + k] == self.now, live && tick == lon, live]
                };
                for i in 0..3 { self.sets[i][256 + k] = v[i] as u16; self.sets[i][384 + k] = 0 }
            }
        } else {
            return false;
        }
        for s in &mut self.sets {
            for i in (1..256).rev() { s[i] = s[2 * i] + s[2 * i + 1] }
        }
        true
    }
    fn after_d1(&mut self, b: u8) {
        if matches!(self.st >> 4, 0xc | 0xd) { self.end_event(b) } else { self.f = F::D2 }
    }
    fn contexts(&mut self, c: &mut [u32; NCTX]) {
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
    // e^-x = (e^(-x/256))^256
    let y = -x.clamp(-11.5, 11.5) / 256.0;
    let mut e = 1.0 + y * (1.0 + y * (0.5 + y * (1.0 / 6.0)));
    for _ in 0..8 {
        e *= e;
    }
    1.0 / (1.0 + e)
}
#[inline]
fn dot(w: &[f32; NIN], x: &[f32; NIN]) -> f32 {
    let mut a = [0f32; 8];
    for i in (0..NIN / 8 * 8).step_by(8) {
        for j in 0..8 { a[j] += w[i + j] * x[i + j] }
    }
    let mut t = a.iter().sum::<f32>();
    for i in NIN / 8 * 8..NIN { t += w[i] * x[i] }
    t
}
/// One yes/no question ("does the match go on?") answered from a few small contexts.
struct Flag { p: Vec<u16>, w: Vec<[f32; FN]>, fast: [u16; 32] }
const FN: usize = 8;
impl Flag {
    fn new() -> Self {
        Flag { p: vec![60000; FN << 16], w: vec![[0.3; FN]; 64], fast: [65000; 32] }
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
    /// Deep inside a long match nothing is worth looking at but its length.
    fn quick(&mut self, ac: &mut Ac, b: bool, len: u32) -> bool {
        let p = &mut self.fast[len.ilog2() as usize];
        let b = ac.bit(b as u32, (*p as u32).clamp(32, 65535));
        if b != 0 { *p += (65535 - *p + 63) >> 6 } else { *p -= *p >> 6 }
        b != 0
    }
}
struct Mixer {
    stretch: Vec<f32>,
    tab: Vec<Vec<u32>>, // per context: 22-bit probability << 10 | count
    w: Vec<[f32; NIN]>,
    w2: Vec<[f32; NIN]>,
    rate: [u32; 256],
    bits: f32, // coded so far
}
impl Mixer {
    fn new() -> Self {
        // invert squash numerically
        let mut stretch = vec![0f32; 4096];
        let mut x = -9.0f32;
        for (i, s) in stretch.iter_mut().enumerate() {
            while x < 9.0 && squash(x) < (i as f32 + 0.5) / 4096.0 {
                x += 1.0 / 512.0;
            }
            *s = x;
        }
        let mut rate = [0; 256];
        for (i, r) in rate.iter_mut().enumerate() {
            *r = (65536.0 / (i as f32 + 1.6)) as u32;
        }
        Mixer { stretch, tab: (0..NT).map(|_| vec![1 << 31; 1 << SLOTBITS]).collect(), w: vec![[0.15; NIN]; 8 * 256 * 16], w2: vec![[0.15; NIN]; 8 * 256], bits: 0.0, rate }
    }
    fn byte(&mut self, ac: &mut Ac, b: u8, ctx: &[u32; NCTX], f: usize, conf: usize, exp: Option<u8>, sets: Option<&[[u16; 512]; 3]>, sel: usize) -> u8 {
        let mut c0 = 1u32;
        for i in (0..8).rev() {
            let mut inp = [0f32; NIN];
            let mut slot = [0usize; NT];
            let mut sc = [0u32; NSET];
            let mut m2 = 0;
            if let Some(t) = sets {
                let n = |i: usize, b: usize| t[i][c0 as usize * 2 + b] as u32;
                let q = |i: usize| n(i, 0).min(7) * 8 + n(i, 1).min(7);
                let (a, b, c) = (q(0), q(1), q(2));
                let two = |x: u32| (x >> 3).min(2) * 3 + (x & 7).min(2);
                m2 = 1 + two(a) as usize * 9 + two(c) as usize;
                let e = exp.map_or(9, |e| if (e as u32 | 256) >> (i + 1) == c0 { (e >> i & 1) as u32 } else { 2 });
                sc = [h(&[a, sel as u32, 1]), h(&[b, a, sel as u32, 2]), h(&[c, a, sel as u32, 3]), h(&[a, b, c, e, sel as u32]), h(&[two(a), two(b), two(c), e, sel as u32, c0])];
            }
            for j in 0..NT {
                let x = if j < NCTX { ctx[j] ^ c0.wrapping_mul(0x9E3779B1) } else if m2 > 0 { sc[j - NCTX] } else { slot[j] = usize::MAX; continue };
                let s = (x).wrapping_mul(0x2545F491) as usize >> (32 - SLOTBITS);
                slot[j] = s;
                let v = self.tab[j][s];
                let n = v & 1023;
                if n > 0 {
                    let st = self.stretch[(v >> 20) as usize];
                    inp[j] = st;
                    inp[NT + j] = if n > 3 { st } else { 0.0 } + ((v >> 20) as f32 - 2048.0) / 1024.0;
                }
            }
            inp[NIN - 1] = 0.3;
            if let Some(e) = exp {
                let e = e as u32 | 256;
                if e >> (i + 1) == c0 {
                    inp[NIN - 2] = if e >> i & 1 != 0 { 1.0 } else { -1.0 };
                }
            }
            let w = &mut self.w[(f * 16 + conf) * 256 + c0 as usize];
            let v = &mut self.w2[f * 256 + m2 + 100 * sel];
            let (a, b2) = (dot(w, &inp), dot(v, &inp));
            let p = squash((a + b2) * 0.5);
            let bit = ac.bit((b >> i & 1) as u32, ((p * 65536.0) as u32).clamp(1, 65535));
            // each set learns from its own error, which keeps both honest
            self.bits += 1.0;
            let r = 0.0015 + 0.012 / (1.0 + self.bits / 3e6);
            let (ga, gb) = ((bit as f32 - squash(a)) * r, (bit as f32 - squash(b2)) * r * 0.5);
            for ((w, v), x) in w.iter_mut().zip(v.iter_mut()).zip(&inp) {
                *w += ga * x;
                *v += gb * x;
            }
            for j in 0..NT {
                if slot[j] == usize::MAX { continue }
                let v = &mut self.tab[j][slot[j]];
                let (p, n) = (*v >> 10, *v & 1023);
                let r = self.rate[n as usize];
                let p = if bit != 0 { p + (((4194303 - p) as u64 * r as u64) >> 16) as u32 } else { p - ((p as u64 * r as u64) >> 16) as u32 };
                *v = p << 10 | (n + 1).min(if j < 2 || j >= NCTX { 250 } else { 60 });
            }
            c0 = c0 << 1 | bit;
        }
        c0 as u8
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
    long: Finder,
    short: Finder,
    flag: Flag,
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
        Codec { ac, midi: Midi::new(), mix: Mixer::new(), long: Finder::new(LONG, 22), short: Finder::new(SHORT, 18), flag: Flag::new() }
    }
    /// At an event start, with a good match: copy the predicted event if a coded flag says so.
    fn follow(&mut self, hist: &mut [u8], p: usize, end: usize) -> usize {
        let q = self.long.m.ptr;
        let mut st = self.midi.st;
        let Some(n) = next_event(&hist[..p], q, &mut st).map(|e| e - q) else { return 0 };
        if n > end - p { return 0 }
        let hit = self.ac.out.is_some() && hist[q..q + n] == hist[p..p + n];
        let len = self.long.m.len;
        let hit = if len > 1500 { self.flag.quick(&mut self.ac, hit, len) } else {
            let m = &mut self.midi;
            m.find_due();
            let (dz, k) = (hist[q] != 0, hist[q + n.max(2) - 2] as u32);
            let s = (st as usize & 15) << 7 | k as usize & 127;
            let (live, due) = (m.head[s] != 0 && m.alive(m.head[s]), m.due[s] != 0 && !dz);
            let other = self.short.tab[self.short.slot(hist, p)] as usize; // what followed last time
            let agree = if p < SHORT || other == 0 || other == q { 0 } else if hist[other..p].get(..n) == Some(&hist[q..q + n]) { 1 } else { 2 };
            let l = len.max(1).ilog2();
            let (e, pst) = (m.ev[0], st as u32);
            let note = (pst >> 4) << 3 | (live as u32) << 2 | (due as u32) << 1 | dz as u32;
            let due_left = m.chn[st as usize & 15][2].min(3) as u32;
            let c = [
                h(&[l, self.long.m.miss.min(3)]),
                h(&[pst, e >> 16, dz as u32, agree]),
                h(&[note, e >> 20, agree, l]),
                h(&[note, k.wrapping_sub(e >> 8 & 255), (e >> 8 & 255).wrapping_sub(m.ev[1] >> 8 & 255), agree]),
                h(&[pst, k, e]),
                h(&[agree, len.min(255), note]),
                h(&[note, due_left, m.run[0].min(20), agree]),
                h(&[pst, k, m.run[0].min(20), self.long.m.miss.min(3)]),
            ];
            self.flag.code(&mut self.ac, hit, &c, (agree * 16 + l.min(15)) as usize, &self.mix.stretch)
        };
        if !hit { return 0 }
        // ponytail: deep inside long matches only some positions are indexed; the source already is
        if p >= 1 && (len < 1024 || p & 1023 < 16) { self.short.index(hist, p, false) }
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
    /// Code hist[p..p+u.len] (decoding: fill it in).
    fn unit(&mut self, hist: &mut [u8], mut p: usize, u: Unit, tick: Tick) -> Res<()> {
        let end = p + u.len;
        self.midi.start(u.cont);
        let mut told = p;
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
            if ev && self.long.m.len >= MINRUN {
                let n = self.follow(hist, p, end);
                if n > 0 {
                    p += n;
                    continue;
                }
            }
            let mut c = [0u32; NCTX];
            self.midi.contexts(&mut c);
            let (e1, e2) = (self.long.expect(hist), self.short.expect(hist));
            let q = |m: &Match| if m.ptr == 0 { 0 } else { 1 + m.len.min(15).max(m.len.min(400) / 16) };
            let f = self.midi.f as usize;
            c[13] = h(&[e1.map_or(999, |x| x as u32), q(&self.long.m), f as u32, 77]);
            c[14] = h(&[e2.map_or(999, |x| x as u32), q(&self.short.m), f as u32, 78]);
            c[15] = h(&[e1.map_or(999, |x| x as u32), e2.map_or(999, |x| x as u32), self.midi.ev[0] >> 8, f as u32]);
            let lv = |m: &Match| match (m.ptr, m.len) { (0, _) => 0, (_, 0) => 1, (_, 1..=15) => 2, _ => 3 };
            let conf = lv(&self.long.m) * 4 + lv(&self.short.m);
            let sets = self.midi.candidates().then_some(&self.midi.sets);
            let sel = (self.midi.f == F::D1 && self.midi.st >> 4 == 9) as usize;
            let b = self.mix.byte(&mut self.ac, hist[p], &c, f, conf, e1.or(e2), sets, sel);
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
    let mut out = vec![];
    {
        let mut c = Codec::new(Ac::enc(&mut out));
        let mut p = 0;
        for &u in units {
            c.unit(raw, p, u, tick)?;
            p += u.len;
        }
        c.ac.finish()?;
    }
    Ok(out)
}
fn unpack_block(comp: &[u8], units: &[Unit], want: Option<u64>, fast: bool, mut raw: Vec<u8>, tick: Tick) -> Res<Vec<u8>> {
    let len = units.iter().map(|u| u.len).sum();
    if fast {
        let raw = fast::unpack(comp, len, raw)?;
        tick(len as u64);
        return if want.is_none_or(|h| hash(&raw) == h) { Ok(raw) } else { Err("block checksum mismatch".into()) };
    }
    raw.clear();
    raw.resize(len, 0);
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
    /// The index as it is stored: varints, packed as .xz (see FORMAT.md).
    fn write(&self) -> Res<Vec<u8>> {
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
        fast::xz(&v[..], v.len())
    }
    fn parse(v: &[u8]) -> Res<Index> {
        let bad = "corrupt index";
        let mut all = vec![];
        liblzma::bufread::XzDecoder::new(v).take(1 << 30).read_to_end(&mut all)?;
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
            left = left.checked_sub(n).ok_or(bad)?;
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
            ix.files.push((String::from_utf8(name.to_vec())?, us));
        }
        if left != 0 { return Err(bad.into()) }
        Ok(ix)
    }
    /// The index of archives '1' and '2', arithmetic coded. Only read any more.
    fn old(ac: &mut Ac) -> Res<Index> {
        let mut x = Index::default();
        let mut n: Vec<Num> = (0..8).map(|_| Num::new()).collect();
        let len = |n: &mut Num, ac: &mut Ac| -> Res<usize> {
            let l = n.read(ac) as usize;
            if l > 1 << 26 || ac.over > 8 { Err("corrupt index".into()) } else { Ok(l) }
        };
        let mut prev = [0u32; 2];
        for _ in 0..len(&mut n[0], ac)? {
            // lengths repeat a lot: "same as last", "same as the one before", or new
            let l = match n[1].read(ac) { 0 => prev[0], 1 => prev[1], _ => n[2].read(ac) };
            if l != prev[0] { prev = [l, prev[0]] }
            x.units.push(Unit { len: l as usize, cont: n[3].read(ac) != 0 });
        }
        let mut left = x.units.len();
        for _ in 0..len(&mut n[0], ac)? {
            let b = (n[4].read(ac) as usize, n[5].read(ac) as usize, ac.flat(64));
            left = left.checked_sub(b.0).ok_or("corrupt index")?;
            x.blocks.push(b);
        }
        for _ in 0..len(&mut n[0], ac)? {
            let name = (0..len(&mut n[0], ac)?).map(|_| ac.flat(8) as u8).collect();
            let (mut us, mut last) = (vec![], 0u32); // tracks usually refer to the unit after the previous one
            for _ in 0..len(&mut n[0], ac)? {
                let u = last.wrapping_add(n[6].read(ac)).wrapping_sub(1 << 20);
                last = u.wrapping_add(1);
                if u as usize >= x.units.len() { return Err("corrupt index".into()) }
                us.push(u);
            }
            x.files.push((String::from_utf8(name)?, us));
        }
        if left != 0 || ac.over > 8 { return Err("corrupt index".into()) }
        Ok(x)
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
        let mut m = [0u8; 17];
        r.read_exact(&mut m)?;
        if m[..4] != MAGIC[..] || !matches!(m[4], b'1'..=b'4') { return Err("not a midz archive".into()) }
        let mut v = vec![];
        Read::take(&mut *r, u32::from_le_bytes(m[5..9].try_into()?) as u64).read_to_end(&mut v)?;
        if hash(&v) != u64::from_le_bytes(m[9..17].try_into()?) { return Err("index checksum mismatch".into()) }
        let ix = if m[4] < b'3' { Index::old(&mut Ac::dec(&v[..]))? } else { Index::parse(&v)? };
        Ok(Index { fast: matches!(m[4], b'2' | b'3'), ..ix })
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
    let v = ix.write()?;
    ix.fast = fast;
    out.write_all(MAGIC)?;
    out.write_all(if fast { b"3" } else { b"4" })?;
    out.write_all(&(v.len() as u32).to_le_bytes())?;
    out.write_all(&hash(&v).to_le_bytes())?;
    out.write_all(&v)?;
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
}
impl std::ops::Deref for Piece {
    type Target = [u8];
    fn deref(&self) -> &[u8] { &self.block.bytes[self.from..self.to] }
}

type Decoded = Result<Arc<Block>, String>;
/// Units on their way out of an archive: threads run `work`, and `take` gives the units in order.
struct Flow {
    ix: Index,
    order: Vec<u32>,
    at: Vec<(usize, usize)>,
    last: Vec<usize>,  // 1 + last position in `order` needing the block
    start: Vec<usize>, // first unit of each block
    most: usize,       // blocks in memory
    check: bool,       // compare each block with its hash even if its .xz has a checksum
    ready: Mutex<(HashMap<usize, Decoded>, usize)>, // unpacked blocks still needed, and the furthest one asked for
    cv: Condvar,
    pool: Arc<Pool>,
}
impl Flow {
    fn new(ix: Index, order: Vec<u32>, threads: usize, check: bool) -> Flow {
        let at = ix.places();
        let mut last = vec![0; ix.blocks.len()];
        for (i, &u) in order.iter().enumerate() { last[at[u as usize].0] = i + 1 }
        let mut start = vec![0];
        for b in &ix.blocks { start.push(start.last().unwrap() + b.0) }
        // Small blocks take long, some much longer than others: one more keeps the threads busy.
        let most = threads.max(1) + !ix.fast as usize;
        Flow { ix, order, at, last, start, most, check, ready: Mutex::default(), cv: Condvar::new(), pool: Arc::default() }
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
            let mut block = {
                let mut st = self.pool.st.lock().unwrap();
                while !st.stop && st.live >= self.most + st.passed { st = self.pool.cv.wait(st).unwrap() }
                if st.stop { return }
                st.live += 1;
                Block { bytes: st.spare.pop().unwrap_or_default(), pool: self.pool.clone() }
            };
            drop(g);
            let d = comp.map_err(|e| e.to_string()).and_then(|c| {
                // byte 7 of an .xz names its checksum, 0 = none
                let want = (self.check || !self.ix.fast || c.get(7) == Some(&0)).then_some(self.ix.blocks[i].2);
                let units = &self.ix.units[self.start[i]..self.start[i + 1]];
                block.bytes = unpack_block(&c, units, want, self.ix.fast, std::mem::take(&mut block.bytes), tick).map_err(|e| format!("block {i}: {e}"))?;
                Ok(Arc::new(block))
            });
            self.ready.lock().unwrap().0.insert(i, d);
            self.cv.notify_all();
        }
    }
    /// Unit `order[n]`; `n` counts up. Pieces that the caller keeps count as blocks in memory, so one
    /// who keeps all of them waits forever.
    fn take(&self, n: usize) -> Res<Piece> {
        let u = self.order[n] as usize;
        let (b, from) = self.at[u];
        let mut ready = self.ready.lock().unwrap();
        let (further, done) = (b > ready.1, self.last[b] == n + 1);
        ready.1 = ready.1.max(b);
        let pass = |ready: &(HashMap<usize, Decoded>, usize)| {
            self.pool.st.lock().unwrap().passed = ready.0.iter().filter(|(b, d)| **b < ready.1 && d.is_ok()).count();
            self.pool.cv.notify_all();
        };
        if further { pass(&ready) }
        while !ready.0.contains_key(&b) { ready = self.cv.wait(ready).unwrap() }
        let block = ready.0[&b].clone()?;
        if done {
            ready.0.remove(&b);
            if b < ready.1 { pass(&ready) }
        }
        Ok(Piece { block, from, to: from + self.ix.units[u].len })
    }
    fn stop(&self) {
        self.pool.st.lock().unwrap().stop = true;
        self.pool.cv.notify_all();
    }
}
/// Hand the raw bytes of each unit in `order` to `sink`, in order, decoding blocks in parallel ahead of it.
/// At most `threads` blocks are in memory (one more if not `fast`), besides those a later repeat of a track needs.
/// `tick` adds up to `stream_work`. Reads `r` strictly forwards, so it may be a pipe or a socket.
pub fn stream(ix: &Index, r: &mut (dyn Read + Send), order: &[u32], threads: usize, tick: Tick, mut sink: impl FnMut(&[u8]) -> Res<()>) -> Res<()> {
    let flow = Flow::new(ix.clone(), order.to_vec(), threads, true);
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
        let flow = Arc::new(Flow::new(ix, order, threads, false));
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
        let all = [midi.clone(), vec![], vec![7], noise, broken, midi[..midi.len() - 77].to_vec(), big, midi];
        for fast in [false, true] {
            let n = trip(&all, fast);
            assert!(n < 80_000, "{n}");
        }
    }
}
