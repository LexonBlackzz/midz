"""A reader for fast .midz archives, written from FORMAT.md alone. Python's standard library is all it needs.

    python midz.py song.midz              list the tracks
    python midz.py song.midz out.mid      unpack the first file
"""
import lzma, struct, sys


def varint(b, p):
    v = shift = 0
    while True:
        x = b[p]
        p += 1
        v |= (x & 127) << shift
        if x < 128:
            return v, p
        shift += 7


def varints(b):
    p, out = 0, []
    while p < len(b):
        v, p = varint(b, p)
        out.append(v)
    return out


def unpack(packed, size):
    """A fast block's bytes."""
    b, p, sizes, parts = lzma.decompress(packed), 0, [], []
    for _ in range(4):
        n, p = varint(b, p)
        sizes.append(n)
    for n in sizes:
        parts.append(b[p:p + n])
        p += n
    literals, at, out, last = parts[3], 0, bytearray(), [0, 0, 0]
    for run, length, d in zip(*map(varints, parts[:3])):
        out += literals[at:at + run]
        at += run
        length += 64
        dist = last[d] if d < 3 else d - 2
        last.pop(min(d, 2))
        last.insert(0, dist)
        if not 0 < dist <= len(out):
            raise ValueError("corrupt block")
        start = len(out) - dist
        piece = out[start:start + length]
        out += (piece * (length // len(piece) + 1))[:length]  # (it may overlap itself)
    out += literals[at:]
    if len(out) != size:
        raise ValueError("corrupt block")
    return bytes(out)


class Midz:
    def __init__(self, path):
        self.f = open(path, "rb")
        magic, kind, size, _hash = struct.unpack("<4scIQ", self.f.read(17))
        if magic != b"MIDZ" or kind not in b"345":
            raise ValueError("not a midz archive this can read")
        self.fast = kind == b"3"
        b, p = lzma.decompress(self.f.read(size)), 0

        def num():
            nonlocal p
            v, p = varint(b, p)
            return v

        def take(n):
            nonlocal p
            p += n
            return b[p - n:p]

        self.units = [divmod(num(), 2) for _ in range(num())]  # (length, continued)
        self.blocks, self.place = [], []  # block: (where in the archive, packed size, size); unit: (block, where in it)
        at = 17 + size
        for i in range(num()):
            n, packed, _hash, inside = num(), num(), take(8), 0
            for length, _ in self.units[len(self.place):][:n]:
                self.place.append((i, inside))
                inside += length
            self.blocks.append((at, packed, inside))
            at += packed
        self.files, new = [], 0  # (name, unit numbers)
        for _ in range(num()):
            name, us = take(num()).decode(), []
            for _ in range(num()):
                u = num()
                us.append(u - 1 if u else new)
                new += u == 0
            self.files.append((name, us))
        self.open = None, b""  # the block unpacked last

    def tracks(self, file=0):
        """[(start in the MIDI, length, first identical track, units)]. The file's first entry is its MThd."""
        groups = []
        for u in self.files[file][1]:
            if self.units[u][1]:
                groups[-1] += (u,)
            else:
                groups.append((u,))
        out, start, seen = [], 0, {}
        for i, g in enumerate(groups):
            length = sum(self.units[u][0] for u in g)
            out.append((start, length, seen.setdefault(g, i), g))
            start += length
        return out

    def unit(self, u):
        block, at = self.place[u]
        if self.open[0] != block:
            if not self.fast:
                raise ValueError("a max archive: only midz itself can unpack it")
            where, packed, size = self.blocks[block]
            self.f.seek(where)
            self.open = block, unpack(self.f.read(packed), size)
        return self.open[1][at:at + self.units[u][0]]


if __name__ == "__main__":
    midz = Midz(sys.argv[1])
    if len(sys.argv) > 2:
        with open(sys.argv[2], "xb") as out:
            for u in midz.files[0][1]:
                out.write(midz.unit(u))
    else:
        for i, (start, length, same, _) in enumerate(midz.tracks()):
            print("head" if i == 0 else i - 1, start, length, "" if same == i else f"= {same - 1}")
