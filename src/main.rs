use midz::{pack, stream, Index, Res, BLOCK};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, Write};

const USAGE: &str = "midz a out.midz files...     compress (\"-=name.mid\" reads stdin)
midz x in.midz [dir]         extract
midz t in.midz               test
midz l in.midz               list files and track starts
midz p in.midz [file [trk]]  stream a file (or one track, numbered as in `l`) to stdout
in.midz can be - for stdin. Options: -f fast to unpack, a bit bigger; -jN threads (about 350 MB of RAM each), -bN MiB per block (default 64)";

fn run() -> Res<()> {
    let mut threads = std::thread::available_parallelism()?.get();
    let mut block = BLOCK << 20;
    let mut fast = false;
    let mut s = vec![];
    for a in std::env::args().skip(1) {
        if a == "-f" { fast = true } else if let Some(n) = a.strip_prefix("-j") { threads = n.parse::<usize>()?.max(1) } else if let Some(n) = a.strip_prefix("-b") { block = n.parse::<usize>()?.clamp(1, 2048) << 20 } else { s.push(a) }
    }
    let s: Vec<&str> = s.iter().map(|x| x.as_str()).collect();
    let open = |f: &str| -> Res<Box<dyn Read + Send>> {
        Ok(if f == "-" { Box::new(io::stdin()) } else { Box::new(BufReader::with_capacity(1 << 20, File::open(f).map_err(|e| format!("{f}: {e}"))?)) })
    };
    let create = |p: &std::path::Path| -> Res<BufWriter<File>> {
        Ok(BufWriter::with_capacity(1 << 20, File::create_new(p).map_err(|e| format!("{}: {e}", p.display()))?))
    };
    match s[..] {
        ["a", out, ref files @ ..] if !files.is_empty() => {
            let mut v: Vec<(String, Box<dyn Read>)> = vec![];
            for f in files {
                if let Some(n) = f.strip_prefix("-=") { v.push((n.into(), open("-")?)); continue }
                let n = std::path::Path::new(f).file_name().ok_or("bad name")?.to_string_lossy().into_owned();
                v.push((n, open(f)?));
            }
            let mut w = create(out.as_ref())?;
            let ix = pack(v, &mut w, block, threads, fast)?;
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
            let mut outs = vec![]; // (writer, units still to come)
            for (n, us) in &ix.files {
                // names come from the archive: never let them leave `dir`
                if n.is_empty() || n == "." || n == ".." || n.contains(['/', '\\', ':', '\0']) { return Err(format!("unsafe name {n:?}").into()) }
                let w: Box<dyn Write> = match &dir { Some(d) => Box::new(create(&d.join(n))?), None => Box::new(io::sink()) };
                outs.push((w, us.len()));
            }
            let mut f = 0;
            stream(&ix, &mut *r, &order, threads, |b| {
                while outs[f].1 == 0 { f += 1 }
                outs[f].1 -= 1;
                Ok(outs[f].0.write_all(b)?)
            })?;
            for (w, _) in &mut outs { w.flush()? }
            ix.files.iter().for_each(|f| eprintln!("{}: OK", f.0));
        }
        ["l", arc] => {
            let ix = Index::read(&mut *open(arc)?)?;
            let at = ix.places();
            let mut out = BufWriter::new(io::stdout().lock());
            for (i, (n, us)) in ix.files.iter().enumerate() {
                writeln!(out, "file {i}: {n}\n{:>7} {:>14} {:>12} {:>6} {:>12}", "trk", "start", "bytes", "block", "in block")?;
                let (mut o, mut t) = (0u64, -2i64); // the MThd is -1, so tracks count from 0
                for &u in us {
                    let (x, (b, p)) = (ix.units[u as usize], at[u as usize]);
                    t += !x.cont as i64;
                    let name = if x.cont { "+".into() } else if t < 0 { "head".into() } else { t.to_string() };
                    writeln!(out, "{name:>7} {o:>14} {:>12} {b:>6} {p:>12}", x.len)?;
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
            stream(&ix, &mut *r, &order, threads, |b| Ok(w.write_all(b)?))?;
            w.flush()?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
