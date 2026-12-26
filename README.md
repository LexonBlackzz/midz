# midz

Compressed archive format for MIDI files, built for black MIDIs. Lossless for any input, multithreaded both ways, streamable without extracting, and with every track's start in an index at the front.

| MIDI | Raw | 7z | midz (`-b192`) |
|---|---|---|---|
| Septette for the Dead Princess, Sink LAST V Merger Update | 142 GB | 140.3 MB* | 0.78 MB |
| Quazar of Sanxion - Funky Stars Final Merged | 28.2 GB | 18.5 MB* | 1.87 MB |
| The Nuker 3 F3 | 4.24 GB | 5.95 MB | 2.18 MB |
| The Nuker 2 - Final 1 | 1.14 GB | 4.17 MB | 1.84 MB |
| Hypernova | 498 MB | 9.45 MB | 6.55 MB |

\* The 7z as it was shared; the others are `7z -mx=9 -md=256m`. Every midz was decoded again and matched the original.

    midz a out.midz files...     compress ("-=name.mid" reads stdin)
    midz x in.midz [dir]         extract
    midz t in.midz               test
    midz l in.midz               list files and track starts
    midz p in.midz [file [trk]]  stream a file, or one track, to stdout

`-jN` sets threads (about 350 MB of RAM each, plus the block), `-bN` the MiB of raw MIDI per block (default 64; bigger is smaller but less parallel).

As a library, `midz::Reader::new(file, 0, threads)` gives a file's MIDI bytes as a plain `Read`.

How it works: identical tracks are stored once. The rest is cut into independent blocks, each coded as "does the predicted event repeat?" flags plus context-mixed bytes. A MIDI parser supplies the predictions, such as which sounding notes are due to end. The format is described at the top of `src/lib.rs`.

Known weak spots: RAM per thread, and speed on dense, varied songs (Hypernova takes minutes each way).

The format may still change. It is meant for MIDIs only: on other data, zip and 7z do better.

License: BSD-3-Clause.
