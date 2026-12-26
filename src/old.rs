//! What early versions made, only to unpack it: max blocks (digits '1' and '4'), and fast ones ('2' and '3').
use super::*;

const NCTX: usize = 16;
const NSET: usize = 5; // contexts made from the candidate sets
const NT: usize = NCTX + NSET;
const NIN: usize = NT * 2 + 4;
const SLOTBITS: u32 = 22;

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

struct Codec<'a> {
    ac: Ac<'a>,
    midi: Midi,
    mix: Mixer,
    long: Finder,
    short: Finder,
    flag: Flag,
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
        let hit = false; // (the coder knows)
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
pub fn unpack(comp: &[u8], units: &[Unit], raw: &mut [u8], tick: Tick) -> Res<()> {
    let mut c = Codec::new(Ac::dec(comp));
    let mut p = 0;
    for &u in units {
        c.unit(raw, p, u, tick)?;
        p += u.len;
    }
    Ok(())
}
/// A fast block: literal bytes before each match | match lengths - 64 | sources | literals. `out`: a used buffer.
pub fn unpack_fast(comp: &[u8], len: usize, mut out: Vec<u8>) -> Res<Vec<u8>> {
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
        let mut l = get(&mut lens)? + 64;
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
