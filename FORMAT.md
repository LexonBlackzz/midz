# The midz format

What you need to write your own reader, in any language. [`examples/midz.py`](examples/midz.py) is a small working one, using only Python's standard library.

All numbers are little-endian. A *varint* is 7 bits per byte, lowest first; the top bit says another byte follows.

## File

| Bytes | |
|---|---|
| 4 | `MIDZ` |
| 1 | `3` = fast, `5` = max (ASCII digits) |
| 4 | size of the index |
| 8 | hash of the index as stored (see below) |
| | the index, an .xz stream |
| | the blocks, one after another |

Digits `1` (max), `2` (fast) and `4` (max) are from early versions; the first two have another index. `midz` still reads them; extract and pack them again to use them elsewhere.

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

## Fast blocks

A block is an .xz stream (LZMA2, one xz block). Unpacked:

1. Four varints: the sizes in bytes of the four parts that follow.
2. *Runs*: varints.
3. *Lengths*: varints.
4. *Distances*: varints.
5. *Literals*: bytes.

To rebuild the block, for each run (there are as many lengths and distances):

1. Copy that many bytes from the literals to the output.
2. Take the next length and add 64. Take the next distance `d`: `0`, `1`, `2` = the last, 2nd last, 3rd last distance, else the distance is `d - 2`.
3. Move that distance to the front of the last three. (`0` changes nothing, `1` swaps the first two, anything else pushes the third out.)
4. Copy that many bytes from that distance back in the output. The source may overlap what is being written, as in LZ77: copy forwards.

At the end, copy the literals that are left. Matches always start and end between two MIDI events, and never cross into another unit.

Any .xz or LZMA2 decoder will do, including your own.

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
