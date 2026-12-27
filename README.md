# midz

Compressed archive format for MIDI files, built for black MIDIs. Lossless for any input, multithreaded both ways, streamable without extracting, and with every track's start in an index at the front.

| MIDI | Raw | 7z | midz | midz max (`-m`) |
|---|---|---|---|---|
| Septette for the Dead Princess, Sink LAST V Merger Update | 142 GB | 140.3 MB* | 0.94 MB | 0.76 MB |
| Quazar of Sanxion - Funky Stars Final Merged | 28.2 GB | 18.5 MB* | 2.05 MB | 1.69 MB |
| The Nuker 3 F3 | 4.24 GB | 5.95 MB | 3.19 MB | 2.17 MB |
| The Nuker 2 - Final 1 | 1.14 GB | 4.17 MB | 2.33 MB | 1.82 MB |
| Hypernova | 498 MB | 9.45 MB | 8.21 MB | 6.85 MB |
| 100 black MIDIs in one archive | 10.1 GB | 61.9 MB* | 49.2 MB | 35.7 MB** |

midz sizes are with `-b192`; the default `-b64` is 9-15% bigger on the last three, half as big again on Funky Stars, and needs less RAM. Every archive was decoded again and matched the original.

\* The 7z as it was shared; the others are `7z -mx=9 -md=256m`.

\** With the default `-b64`.

By default midz is made to load fast: on a 13600KF, Funky Stars decodes in 2.5 s and the others in under half a second. Max is for archiving: Hypernova takes about half a minute to unpack, the others 5 to 15 seconds.

    midz a out.midz files...     compress ("-=name.mid" reads stdin)
    midz x in.midz [dir]         extract
    midz t in.midz               test
    midz l in.midz               list files, track starts and which tracks are identical
    midz p in.midz [file [trk]]  stream a file, or one track, to stdout

`-m` packs smallest, `-jN` sets threads (with `-m`, about 100 MB of RAM each, plus the block), `-bN` the MiB of raw MIDI per block (default 64, at most 512).

As a library, `midz::Reader::new(file, 0, threads)` gives a file's MIDI bytes as a plain `Read`. `Reader::unit` hands out a track at a time (or a part of a huge one) without copying it, to pass to other threads.

**For players:** merged black MIDIs are mostly copies of the same tracks, and the index says which, before anything is unpacked. `Index::tracks` lists every track's start, length and the first one identical to it, and `Reader::unique` leaves the repeats out. In Septette, 58,910 of 60,300 tracks are repeats: with this, Kimrashi loads its 17.7 billion notes in about 1 s instead of 34 s, using 0.8 GB of RAM instead of 3.7.

**Other languages:** [FORMAT.md](FORMAT.md) has all you need to write your own reader for the default (fast) archives, and [examples/midz.py](examples/midz.py) is a small one in plain Python.

**7-Zip:** with [this plugin](7zip/README.md), 7-Zip on Windows can open and extract `.midz` files too.

How it works: identical tracks are stored once, and the rest is cut into independent blocks. By default, long repeats of any length are cut out of each block, what is left is sorted (all times together, all keys, all velocities), and LZMA2 packs it (`src/fast.rs`). With `-m`, a MIDI parser predicts each event, such as which sounding notes are due to end, and a context-mixing coder stores only the surprises.

Known weak spot: whole blocks are held in RAM while loading, one per thread. `Reader` with 2 or 3 threads is enough for fast archives.

An archive can hold many files; tracks they have in common are stored once.

The format may still change. It is meant for MIDIs only: on other data, zip and 7z do better.

License: BSD-3-Clause.
