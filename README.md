# midz

Compressed archive format for MIDI files, built for black MIDIs. Lossless for any input, multithreaded both ways, streamable without extracting, and with every track's start in an index at the front.

| MIDI | Raw | 7z | midz | midz max (`-m`) |
|---|---|---|---|---|
| Septette for the Dead Princess, Sink LAST V Merger Update | 142 GB | 140.3 MB* | 1.62 MB | 0.78 MB |
| Quazar of Sanxion - Funky Stars Final Merged | 28.2 GB | 18.5 MB* | 3.58 MB | 1.87 MB |
| The Nuker 3 F3 | 4.24 GB | 5.95 MB | 3.91 MB | 2.18 MB |
| The Nuker 2 - Final 1 | 1.14 GB | 4.17 MB | 3.16 MB | 1.84 MB |
| Hypernova | 498 MB | 9.45 MB | 8.40 MB | 6.55 MB |

midz sizes are with `-b192`; the default `-b64` is 12-16% bigger on the last three and needs less RAM. Every archive was decoded again and matched the original.

\* The 7z as it was shared; the others are `7z -mx=9 -md=256m`.

By default midz is made to load fast: on a 13600KF, Funky Stars decodes in 2.5 s and the others in under half a second. Max is for archiving: Hypernova takes about a minute to unpack.

    midz a out.midz files...     compress ("-=name.mid" reads stdin)
    midz x in.midz [dir]         extract
    midz t in.midz               test
    midz l in.midz               list files and track starts
    midz p in.midz [file [trk]]  stream a file, or one track, to stdout

`-m` packs smallest, `-jN` sets threads (with `-m`, about 350 MB of RAM each, plus the block), `-bN` the MiB of raw MIDI per block (default 64).

As a library, `midz::Reader::new(file, 0, threads)` gives a file's MIDI bytes as a plain `Read`.

How it works: identical tracks are stored once, and the rest is cut into independent blocks. By default, long repeats of any length are cut out of each block and LZMA2 packs what is left (`src/fast.rs`). With `-m`, a MIDI parser predicts each event, such as which sounding notes are due to end, and a context-mixing coder stores only the surprises. The format is described at the top of `src/lib.rs`.

Known weak spot: whole blocks are held in RAM while loading.

The format may still change. It is meant for MIDIs only: on other data, zip and 7z do better.

License: BSD-3-Clause.
