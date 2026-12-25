"""Minimal exFAT writer, for test images on systems without a mountable exFAT."""
import struct


class ExFat:
    def __init__(self, path):
        self.f = open(path, "r+b")
        b = self.f.read(512)
        assert b[3:11] == b"EXFAT   "
        ss = 1 << b[108]
        self.cs = ss << b[109]
        self.fat = struct.unpack_from("<I", b, 80)[0] * ss
        self.data = struct.unpack_from("<I", b, 88)[0] * ss
        self.count = struct.unpack_from("<I", b, 92)[0]
        self.root = struct.unpack_from("<I", b, 96)[0]
        root = self.read(self.root)
        bm = next(root[i:i + 32] for i in range(0, len(root), 32) if root[i] == 0x81)
        self.bitmap = struct.unpack_from("<I", bm, 20)[0]
        self.free = self.root + 1
        self.pos = {self.root: next(i for i in range(0, len(root), 32) if root[i] == 0)}

    def at(self, c):
        return self.data + (c - 2) * self.cs

    def read(self, c):
        self.f.seek(self.at(c))
        return bytearray(self.f.read(self.cs))

    def mark(self, first, n, used):
        self.f.seek(self.at(self.bitmap))
        b = bytearray(self.f.read((self.count + 7) // 8))
        for c in range(first - 2, first - 2 + n):
            b[c // 8] = b[c // 8] | 1 << c % 8 if used else b[c // 8] & ~(1 << c % 8)
        self.f.seek(self.at(self.bitmap))
        self.f.write(b)

    def add(self, parent, name, data=None):
        """Adds a file, or a one-cluster folder without data. Returns (first cluster, entry offset, slots)."""
        size = self.cs if data is None else len(data)
        n = max(1, -(-size // self.cs))
        first, self.free = self.free, self.free + n
        self.mark(first, n, True)
        self.f.seek(self.at(first))
        self.f.write(bytes(self.cs) if data is None else data)
        u = name.encode("utf-16-le")
        names = [u[i:i + 30].ljust(30, b"\0") for i in range(0, len(u), 30)]
        stamp = (2024 - 1980) << 25 | 5 << 21 | 6 << 16 | 12 << 11
        e = bytearray(struct.pack("<BBHHHIII12x", 0x85, len(names) + 1, 0, 0x10 if data is None else 0x20, 0, stamp, stamp, stamp))
        e += struct.pack("<BBBBHHQIIQ", 0xC0, 3, 0, len(name), 0, 0, size, 0, first, size)
        for x in names:
            e += b"\xc1\0" + x
        s = 0
        for i, x in enumerate(e):
            if i not in (2, 3):
                s = ((s << 15 | s >> 1) + x) & 0xFFFF
        struct.pack_into("<H", e, 2, s)
        off = self.at(parent) + self.pos[parent]
        self.pos[parent] += len(e)
        assert self.pos[parent] < self.cs
        self.f.seek(off)
        self.f.write(e)
        if data is None:
            self.pos[first] = 0
        return first, off, len(e) // 32, n

    def delete(self, entry):
        first, off, slots, n = entry
        for i in range(slots):
            self.f.seek(off + i * 32)
            t = self.f.read(1)[0]
            self.f.seek(off + i * 32)
            self.f.write(bytes([t & 0x7F]))
        self.mark(first, n, False)

    def close(self):
        self.f.close()
