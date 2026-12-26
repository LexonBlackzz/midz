# The midz format

What you need to write your own reader, in any language. [`examples/midz.py`](examples/midz.py) is a small working one, using only Python's standard library.

All numbers are little-endian. A *varint* is 7 bits per byte, lowest first; the top bit says another byte follows.

## File

| Bytes | |
|---|---|
| 4 | `MIDZ` |
| 1 | `1`, the version (an ASCII digit) |
| 1 | `f` = fast, `m` = max |
| 4 | size of the index |
| 8 | hash of the index as stored (see below) |
| | the index, an .xz stream |
| | the blocks, one after another |

## Index

Unpacked, it is all varints, except where noted:

1. Number of units, then for each: `length * 2 + continued`.
2. Number of blocks, then for each: number of units, packed size, 8-byte hash of its unpacked bytes.
3. Number of files, then for each: length of its name, the name (UTF-8), number of units, then for each unit: `0` = the first unit not used so far, `n` = unit `n - 1`, again.

A **file** is its units, joined. A **unit** is the MThd chunk, a whole MTrk chunk (with its 8-byte header), or a part of a very long track. Parts after the first are marked *continued*, and each part begins at an event. Continued parts always follow the one before. (What isn't a MIDI is cut up anyhow.)

A **block** is its units, joined, in the order they are listed. Unit 0 is at the start of block 0. No unit is in two blocks. Add up packed sizes to find where each block is in the archive.

So from the index alone, without unpacking anything, you know:

- **where every track starts**: add up unit lengths.
- **which tracks are identical**: they are the same list of units. Load one and reuse it. In one 60,300-track merge, 58,910 are repeats: 139 of 142 GB.
- **what can be done at the same time**: every block, as none needs another.

## Limits

A few bytes can claim to be anything, so readers should refuse what is beyond these, and writers must stay within them:

- The index is at most 16 MB unpacked, and unpacking it takes at most 80 MB of memory (`xz -9` is fine).
- A block is at most 512 MB of MIDI. The units in it add up to that, before anything is unpacked.
- A fast block's .xz holds at most twice as many bytes as the block has, and 1024. Its dictionary is no bigger than one and a half times that.

How big a file is in all says nothing: 142 GB of MIDI can honestly be 1 MB. Don't keep more in memory than you need, and check names before you create files: they can be `..` or have a `/` in them.

## Fast blocks

A block is an .xz stream (LZMA2, one xz block). Any .xz or LZMA2 decoder will do, including your own. Unpacked:

1. One byte, *how* keys are written: `0`, `1` or `2` (see below).
2. Ten varints: the sizes in bytes of the ten parts.
3. The parts, one after another. Each is read from its start as you go:

| Part | |
|---|---|
| Runs | varints: how many bytes of events come before each match |
| Lengths | varints: each match's length, less 64 |
| Distances | 4 bytes each, **highest byte first** |
| Times | each event's delta time, as in the MIDI |
| Kinds | one byte for each event |
| Keys | each event's first data byte |
| On | second data bytes of `9x` events (note on) |
| Off | second data bytes of `8x` events (note off) |
| Other | second data bytes of all other events |
| Rest | SysEx and meta events, and what isn't an event |

To rebuild the block, for each run (there are as many lengths and distances):

1. Write events (below) until they are exactly as many bytes as the run says. It can be 0.
2. Take the next length and add 64. Take the next distance `d`: `0`, `1`, `2` = the last, 2nd last, 3rd last distance, else the distance is `d - 2`.
3. Move that distance to the front of the last three. (`0` changes nothing, `1` swaps the first two, anything else pushes the third out.)
4. Copy that many bytes from that distance back in the output. The source may overlap what is being written, as in LZ77: copy forwards.

At the end, write events until the block has its full size. Matches always start and end between two MIDI events, and never cross into another unit.

**An event** starts with its byte from *Kinds*:

- `0`: not an event (a chunk's header, or something broken). Take a varint from *Rest*, and write that many bytes from there. Nothing else.
- `8` to `14`: an event that has no status byte in the MIDI, because it goes on with the last one (running status), whose upper half this is.
- `128` and up: this is the event's status byte.

Then write, in this order:

1. Bytes from *Times*, up to and including the first one below 128.
2. The status byte, if there is one.
3. For `F0` and up: from *Rest*, the type (for `FF` only), the length as in the MIDI, and as many bytes. The event ends here.
4. The key. If *how* is `0`, add the next byte of *Keys* to the last key written this way (from 0 at the start of the block, only the lowest 8 bits). If it is `1`, take it from *Keys* as it is. If it is `2`, take it from *Kinds*: it is right behind the event's own byte, and *Keys* is empty.
5. Unless the upper half of the status is `C` or `D`: a byte from *On* if it is `9`, from *Off* if it is `8`, else from *Other*.

## Max blocks

Made for size, not for other readers: a context-mixing model has to be matched bit for bit, floating point included. `src/lib.rs` is the only description. The index is the same, so you can still list tracks.

## Hash

You can skip it: each .xz stream has its own CRC32, unless the archive was converted from an old one. For the exact bytes:

```
x = length ^ 0x9E3779B97F4A7C15,  y = 0x1234567          (64 bits, wrapping)
for each 8-byte word w, then the rest padded with zeros to 8 bytes (even if there is no rest), then 0:
    x = rotate_left((x ^ w) * 0x9E3779B97F4A7C15, 29)
    y = (rotate_left(y, 17) ^ w) * 0xD6E8FEB86659FD93
hash = x ^ rotate_left(y, 32)
```

## Untrusted files

Check that sizes stay inside the data, unit numbers exist, blocks' units add up to all units, and distances are neither 0 nor longer than the output so far.
