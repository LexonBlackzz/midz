use midz::{pack, stream, stream_work, Index, Res, Tick, BLOCK, MOST};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, IsTerminal, Read, Seek, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

const USAGE: &str = "midz a out.midz files...     compress (\"-=name.mid\" reads stdin)
midz x in.midz [dir]         extract
midz t in.midz               test
midz l in.midz               list files, track starts and which tracks are identical
midz p in.midz [file [trk]]  stream a file (or one track, numbered as in `l`) to stdout
in.midz can be - for stdin. Options: -m max: smallest, but slower both ways; -jN threads (with -m, about 100 MB of RAM each), -bN MiB per block (default 64)";

/// Run `f` with a progress bar on stderr, if that is a terminal. `total` 0 = not known.
/// `f`'s ticks add up to `total`; `size` is what that is in MIDI bytes, for the speed.
fn with_bar<T>(total: u64, size: u64, f: impl FnOnce(Tick) -> T) -> T {
    let done = AtomicU64::new(0);
    let tick = |n| { done.fetch_add(n, Relaxed); };
    if !io::stderr().is_terminal() { return f(&tick) }
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    std::thread::scope(|s| {
        s.spawn(|| {
            let (start, stopped) = (Instant::now(), stopped);
            let mut seen = std::collections::VecDeque::from([(0.0, 0)]); // the last 10 seconds: easy blocks finish first, so the average misleads
            while stopped.recv_timeout(Duration::from_millis(200)) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                let now = (start.elapsed().as_secs_f64(), done.load(Relaxed));
                seen.push_back(now);
                if seen.len() > 50 { seen.pop_front(); }
                let rate = (now.1 - seen[0].1) as f64 / (now.0 - seen[0].0);
                eprint!("\r{:<78}", bar(now.1, total, size, now.0, rate));
            }
            eprint!("\r{:78}\r", "");
        });
        let r = f(&tick);
        drop(stop);
        r
    })
}
fn bar(done: u64, total: u64, size: u64, secs: f64, rate: f64) -> String {
    let time = |s: f64| { let s = s as u64; if s < 3600 { format!("{}:{:02}", s / 60, s % 60) } else { format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60) } };
    if total == 0 { return format!("{:.2} GB  {:.0} MB/s  {}", done as f64 / 1e9, rate / 1e6, time(secs)) }
    let part = (done as f64 / total as f64).min(1.0);
    let full = (part * 30.0) as usize;
    let left = if rate > 0.0 { time(total.saturating_sub(done) as f64 / rate) } else { "?".into() };
    format!("[{}{}] {:>3}%  {:.0} MB/s  {left} left", "#".repeat(full), "-".repeat(30 - full), (part * 100.0) as u32, rate / total as f64 * size as f64 / 1e6)
}

/// Names come from the archive: they must not leave the folder, or be a device on Windows.
fn safe(n: &str) -> bool {
    let stem = n.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let device = matches!(&stem[..], "CON" | "PRN" | "AUX" | "NUL") || stem.len() == 4 && (stem.starts_with("COM") || stem.starts_with("LPT")) && stem.ends_with(|c: char| c.is_ascii_digit());
    !(n.is_empty() || n == "." || n == ".." || n.contains(['/', '\\', ':', '\0']) || device)
}

fn run() -> Res<()> {
    let mut threads = std::thread::available_parallelism()?.get();
    let mut block = BLOCK << 20;
    let mut fast = true;
    let mut s = vec![];
    for a in std::env::args().skip(1) {
        if a == "-m" { fast = false } else if let Some(n) = a.strip_prefix("-j") { threads = n.parse::<usize>()?.max(1) } else if let Some(n) = a.strip_prefix("-b") { block = n.parse::<usize>()?.clamp(1, MOST) << 20 } else { s.push(a) }
    }
    let s: Vec<&str> = s.iter().map(|x| x.as_str()).collect();
    let open = |f: &str| -> Res<Box<dyn Read + Send>> {
        Ok(if f == "-" { Box::new(BufReader::with_capacity(1 << 20, io::stdin())) } else { Box::new(BufReader::with_capacity(1 << 20, File::open(f).map_err(|e| format!("{f}: {e}"))?)) })
    };
    let size = |ix: &Index, order: &[u32]| order.iter().map(|&u| ix.units[u as usize].len as u64).sum::<u64>();
    let create = |p: &std::path::Path| -> Res<BufWriter<File>> {
        Ok(BufWriter::with_capacity(1 << 20, File::create_new(p).map_err(|e| format!("{}: {e}", p.display()))?))
    };
    match s[..] {
        ["a", out, ref files @ ..] if !files.is_empty() => {
            let mut v: Vec<(String, Box<dyn Read>)> = vec![];
            let mut size = Some(0u64); // of all files, unless one is stdin
            for f in files {
                if let Some(n) = f.strip_prefix("-=") { v.push((n.into(), open("-")?)); size = None; continue }
                let n = std::path::Path::new(f).file_name().ok_or("bad name")?.to_string_lossy().into_owned();
                v.push((n, open(f)?));
                size = size.map(|s| s + std::fs::metadata(f).map_or(0, |m| m.len()));
            }
            let mut w = create(out.as_ref())?;
            let size = size.unwrap_or(0);
            let ix = with_bar(size, size, |tick| pack(v, &mut w, block, threads, fast, tick))?;
            for (n, us) in &ix.files {
                eprintln!("{n}: {} bytes", us.iter().map(|&u| ix.units[u as usize].len as u64).sum::<u64>());
            }
            eprintln!("-> {} bytes, {} blocks", w.stream_position()?, ix.blocks.len());
        }
        ["x", arc] | ["x", arc, _] | ["t", arc] => {
            let mut r = open(arc)?;
            let ix = Index::read(&mut *r)?;
            let dir = (s[0] == "x").then(|| std::path::PathBuf::from(s.get(2).unwrap_or(&".")));
            if let Some(d) = &dir { std::fs::create_dir_all(d)? }
            let order: Vec<u32> = ix.files.iter().flat_map(|f| f.1.iter().copied()).collect();
            if let Some(n) = ix.files.iter().map(|f| &f.0).find(|n| !safe(n)) { return Err(format!("unsafe name {n:?}").into()) }
            // One file is open at a time: its writer, and how many units are still to come.
            let mut files = ix.files.iter();
            let mut next = || -> Res<Option<(Box<dyn Write>, usize)>> {
                let Some((n, us)) = files.next() else { return Ok(None) };
                Ok(Some((match &dir { Some(d) => Box::new(create(&d.join(n))?), None => Box::new(io::sink()) }, us.len())))
            };
            let mut now = next()?;
            with_bar(stream_work(&ix, &order), size(&ix, &order), |tick| stream(&ix, &mut *r, &order, threads, tick, |b| {
                while let Some((w, 0)) = &mut now {
                    w.flush()?;
                    now = next()?;
                }
                let (w, left) = now.as_mut().ok_or("no file")?;
                *left -= 1;
                Ok(w.write_all(b)?)
            }))?;
            while let Some((w, _)) = &mut now {
                w.flush()?;
                now = next()?;
            }
            ix.files.iter().for_each(|f| eprintln!("{}: OK", f.0));
        }
        ["l", arc] => {
            let ix = Index::read(&mut *open(arc)?)?;
            let at = ix.places();
            let mut out = BufWriter::new(io::stdout().lock());
            for (i, (n, us)) in ix.files.iter().enumerate() {
                writeln!(out, "file {i}: {n}\n{:>7} {:>14} {:>12} {:>6} {:>12} {:>8}", "trk", "start", "bytes", "block", "in block", "same as")?;
                let tracks = ix.tracks(i);
                let (mut o, mut t) = (0u64, -2i64); // the MThd is -1, so tracks count from 0
                for &u in us {
                    let (x, (b, p)) = (ix.units[u as usize], at[u as usize]);
                    t += !x.cont as i64;
                    let name = if x.cont { "+".into() } else if t < 0 { "head".into() } else { t.to_string() };
                    let same = tracks.get(t as usize).filter(|k| !x.cont && k.same_as != t as usize).map_or(String::new(), |k| format!(" {:>8}", k.same_as));
                    writeln!(out, "{name:>7} {o:>14} {:>12} {b:>6} {p:>12}{same}", x.len)?;
                    o += x.len as u64;
                }
            }
            out.flush()?;
        }
        ["p", arc] | ["p", arc, _] | ["p", arc, _, _] => {
            let mut r = open(arc)?;
            let ix = Index::read(&mut *r)?;
            let us = &ix.files.get(s.get(2).map_or(Ok(0), |x| x.parse::<usize>())?).ok_or("no such file")?.1;
            let mut order = us.clone();
            if let Some(t) = s.get(3) {
                let (t, mut n) = (t.parse::<i64>()?, -2);
                order.retain(|&u| { n += !ix.units[u as usize].cont as i64; n == t });
                if order.is_empty() { return Err("no such track".into()) }
            }
            let mut w = io::stdout().lock();
            with_bar(stream_work(&ix, &order), size(&ix, &order), |tick| stream(&ix, &mut *r, &order, threads, tick, |b| Ok(w.write_all(b)?)))?;
            w.flush()?;
        }
        _ => return Err(format!("midz, build {}\n\n{USAGE}", option_env!("BUILD").unwrap_or("made at home")).into()),
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
