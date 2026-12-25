#!/usr/bin/env python3
"""End-to-end check: real filesystems, real deletions, real formats.

Every recovered file is compared with the original by SHA-256.
Needs root (loop mounts), ntfs-3g, dosfstools, exfatprogs, mtools, e2fsprogs,
xfsprogs, btrfs-progs, xorriso.

Usage: e2e.py [--photorec] [scenario...]
"""
import hashlib, os, random, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from exfat_writer import ExFat

CLI = os.path.join(HERE, "../target/release/salvor-cli")
MB = 1 << 20
args = [a for a in sys.argv[1:] if not a.startswith("-")]
work = tempfile.mkdtemp(prefix="salvor-e2e-")
corpus = os.environ.get("SALVOR_CORPUS") or os.path.join(work, "corpus")
if not os.path.isdir(corpus):
    subprocess.run([sys.executable, os.path.join(HERE, "corpus.py"), corpus], check=True)
FILES = {n: open(os.path.join(corpus, n), "rb").read() for n in sorted(os.listdir(corpus))}
SHA = lambda b: hashlib.sha256(b).hexdigest()
FOLDERS = ["Trip 2023/Day one", "Trip 2023/Day two", "Büro", "Work/deep/er"]
LAYOUT = {f"{FOLDERS[i % 4]}/{n}": d for i, (n, d) in enumerate(FILES.items())}
scenarios = {}


def sh(*a, **k):
    r = subprocess.run(a, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, **k)
    if r.returncode:
        raise RuntimeError(f"{' '.join(a)}: {r.stdout}")
    return r.stdout


def scenario(full, name, total):
    """Required shares of files recovered with path and name / with name / at all."""
    def deco(f):
        scenarios[f.__name__] = (f, full, name, total)
        return f
    return deco


class Mounted:
    def __init__(self, img, ntfs, opts="loop"):
        self.img, self.ntfs, self.opts = img, ntfs, opts if opts == "loop" else "loop," + opts

    def __enter__(self):
        self.m = tempfile.mkdtemp(dir=work)
        sh("ntfs-3g", "-o", self.opts, self.img, self.m) if self.ntfs else sh("mount", "-o", self.opts, self.img, self.m)
        return self.m

    def __exit__(self, *_):
        sh("sync", "-f", self.m)
        sh("umount", self.m)


def blank(name, mb):
    p = os.path.join(work, name + ".img")
    with open(p, "wb") as f:
        f.truncate(mb * MB)
    return p


def fill(m):
    for p, d in LAYOUT.items():
        os.makedirs(os.path.dirname(os.path.join(m, p)), exist_ok=True)
        with open(os.path.join(m, p), "wb") as f:
            f.write(d)
    # Forces delayed allocation out file by file, like normal use would.
    sh("sync", "-f", m)


def delete_all(m):
    for d in os.listdir(m):
        if d != "lost+found":
            shutil.rmtree(os.path.join(m, d))


def mkntfs(p, *a):
    sh("mkfs.ntfs", "-F", "-Q", "-q", *a, p)


def fat_fill(p, kind):
    sh("mkfs.vfat", "-F", kind, p)
    dirs = sorted({"/".join(f.split("/")[:i]) for f in FOLDERS for i in range(1, f.count("/") + 2)})
    env = dict(os.environ, LC_ALL="C.UTF-8", MTOOLS_SKIP_CHECK="1")
    for d in dirs:
        sh("mmd", "-i", p, "::" + d, env=env)
    for path in LAYOUT:
        sh("mcopy", "-i", p, os.path.join(corpus, os.path.basename(path)), "::" + path, env=env)
    return env


@scenario(0, 0, 1)
def raw_carving(p):
    """No filesystem at all, files surrounded by noise."""
    rnd = random.Random(1)
    with open(p, "wb") as f:
        for d in FILES.values():
            f.write(rnd.randbytes(4096 * rnd.randint(1, 9)))
            f.write(d + rnd.randbytes(-len(d) % 4096))
        f.write(rnd.randbytes(MB))


SPLIT = [n for n, d in FILES.items() if (n.endswith((".png", ".zip", ".docx", ".odt")) or n == "photo exif.jpg") and len(d) > 8192]

PICTURES = ["picture.png", "photo exif.jpg"]


def split(rnd, blobs):
    """Pictures in two to four pieces, ZIP based files in two, with other data between."""
    out = bytearray(rnd.randbytes(8192))
    pieces = []
    for d in blobs:
        d += bytes(-len(d) % 4096)
        n = len(d) // 4096
        most = 1 if d.startswith(b"PK") else 3
        cuts = sorted(rnd.sample(range(1, n), min(n - 1, rnd.randint(1, most))))
        pieces.append([d[a * 4096:b * 4096] for a, b in zip([0] + cuts, cuts + [n])])
    # Round robin: every gap is filled by pieces of the other files and noise.
    while any(pieces):
        for q in pieces:
            if q:
                out += q.pop(0)
                out += rnd.randbytes(4096 * rnd.randint(0, 5))
                out += b"some text\n" * 410 + bytes(4096 - 4100 % 4096) if rnd.random() < 0.3 else b""
        out += bytes(-len(out) % 4096)
    return bytes(out)


# Smaller than a cluster means whole.
@scenario(0, 0, 1)
def fragments(p):
    with open(p, "wb") as f:
        f.write(split(random.Random(3), [FILES[n] for n in SPLIT]))


@scenario(1, 1, 1)
def ntfs_deleted(p):
    mkntfs(p)
    with Mounted(p, True) as m:
        fill(m)
    with Mounted(p, True) as m:
        delete_all(m)


@scenario(1, 1, 1)
def ntfs_compressed(p):
    mkntfs(p, "-C")
    with Mounted(p, True, "compression") as m:
        fill(m)
        used = sum(os.stat(os.path.join(m, q)).st_blocks * 512 for q in LAYOUT)
        assert used < sum(map(len, LAYOUT.values())) * 0.95, "volume is not compressing"
    with Mounted(p, True) as m:
        delete_all(m)


@scenario(1, 1, 1)
def ntfs_reformatted(p):
    ntfs_deleted_base(p)
    mkntfs(p)


def ntfs_deleted_base(p):
    mkntfs(p)
    with Mounted(p, True) as m:
        # mkfs.ntfs puts the MFT at the very start, where a new FAT is written.
        # Enough older files keep the interesting records out of that area.
        os.makedirs(m + "/old")
        for i in range(5000):
            open(f"{m}/old/{i}.txt", "w").write("x" * 20)
        fill(m)


@scenario(1, 1, 1)
def ntfs_formatted_to_fat32(p):
    ntfs_deleted_base(p)
    sh("mkfs.vfat", "-F", "32", p)


@scenario(1, 1, 1)
def ntfs_formatted_to_exfat(p):
    ntfs_deleted_base(p)
    sh("mkfs.exfat", p)


@scenario(1, 1, 1)
def fat32_deleted(p):
    env = fat_fill(p, "32")
    for path in LAYOUT:
        sh("mdel", "-i", p, "::" + path, env=env)


@scenario(1, 1, 1)
def fat16_deleted(p):
    env = fat_fill(p, "16")
    for path in LAYOUT:
        sh("mdel", "-i", p, "::" + path, env=env)


@scenario(1, 1, 1)
def fat16_fragmented(p):
    """Pictures written into gaps, then everything is deleted: FAT forgets the pieces."""
    env = dict(os.environ, LC_ALL="C.UTF-8", MTOOLS_SKIP_CHECK="1")
    sh("mkfs.vfat", "-F", "16", p)
    rnd = random.Random(9)
    d = p + ".d"
    os.makedirs(d)
    for i in range(24):
        open(f"{d}/gap{i:02}.bin", "wb").write(rnd.randbytes(rnd.randint(60_000, 400_000)))
        sh("mcopy", "-i", p, f"{d}/gap{i:02}.bin", "::", env=env)
    shutil.rmtree(d)
    for i in range(0, 24, 2):
        sh("mdel", "-i", p, f"::gap{i:02}.bin", env=env)
    for n in PICTURES:
        sh("mcopy", "-i", p, os.path.join(corpus, n), "::", env=env)
    sh("mdel", "-i", p, *["::" + n for n in PICTURES], *[f"::gap{i:02}.bin" for i in range(1, 24, 2)], env=env)


# After formatting over the same type, names of the top folders are gone with
# the root directory; those below survive.
@scenario(0, 1, 1)
def fat32_reformatted(p):
    fat_fill(p, "32")
    sh("mkfs.vfat", "-F", "32", p)


def exfat_fill(p):
    sh("mkfs.exfat", p)
    x = ExFat(p)
    dirs, entries = {"": x.root}, []
    for path, d in LAYOUT.items():
        parts = path.split("/")
        for i in range(1, len(parts)):
            sub = "/".join(parts[:i])
            if sub not in dirs:
                dirs[sub] = x.add(dirs["/".join(parts[:i - 1])], parts[i - 1])[0]
        entries.append(x.add(dirs["/".join(parts[:-1])], parts[-1], d))
    return x, entries


@scenario(1, 1, 1)
def exfat_deleted(p):
    x, entries = exfat_fill(p)
    for e in entries:
        x.delete(e)
    x.close()


@scenario(0, 1, 1)
def exfat_reformatted(p):
    exfat_fill(p)[0].close()
    sh("mkfs.exfat", p)


@scenario(1, 1, 1)
def ext4_deleted(p):
    sh("mkfs.ext4", "-q", "-F", p)
    with Mounted(p, False) as m:
        fill(m)
    with Mounted(p, False) as m:
        delete_all(m)
        # New files take over inode numbers of deleted ones.
        sh("sync", "-f", m)
        for i in range(5):
            open(f"{m}/new{i}", "w").close()


# The first files' inodes share a block with those mkfs writes.
@scenario(0, 0.9, 1)
def ext4_reformatted(p):
    sh("mkfs.ext4", "-q", "-F", p)
    with Mounted(p, False) as m:
        fill(m)
    sh("mkfs.ext4", "-q", "-F", "-E", "nodiscard", p)


def grow(p, mb):
    os.truncate(p, mb * MB)


@scenario(1, 1, 1)
def xfs_deleted(p):
    grow(p, 320)
    sh("mkfs.xfs", "-q", "-f", p)
    with Mounted(p, False) as m:
        fill(m)
    with Mounted(p, False) as m:
        delete_all(m)
        sh("sync", "-f", m)
        for i in range(5):
            open(f"{m}/new{i}", "w").close()


# The new root folder replaces the old one, and the first inodes with it.
@scenario(0, 0.9, 1)
def xfs_reformatted(p):
    grow(p, 320)
    sh("mkfs.xfs", "-q", "-f", p)
    with Mounted(p, False) as m:
        fill(m)
    sh("mkfs.xfs", "-q", "-f", "-K", p)


def btrfs_fill(p, opts="loop"):
    grow(p, 300)
    sh("mkfs.btrfs", "-q", "-f", p)
    with Mounted(p, False, opts) as m:
        fill(m)


@scenario(1, 1, 1)
def btrfs_deleted(p):
    btrfs_fill(p)
    with Mounted(p, False) as m:
        delete_all(m)


@scenario(1, 1, 1)
def btrfs_zstd(p):
    btrfs_fill(p, "compress-force=zstd")
    with Mounted(p, False) as m:
        delete_all(m)


@scenario(1, 1, 1)
def btrfs_lzo(p):
    btrfs_fill(p, "compress-force=lzo")
    with Mounted(p, False) as m:
        delete_all(m)


@scenario(1, 1, 1)
def btrfs_zlib(p):
    btrfs_fill(p, "compress-force=zlib")
    with Mounted(p, False) as m:
        delete_all(m)


@scenario(1, 1, 1)
def btrfs_reformatted(p):
    btrfs_fill(p)
    sh("mkfs.btrfs", "-q", "-f", "-K", p)


@scenario(1, 1, 1)
def hfs_lost(p):
    """A Mac volume no partition table points to."""
    d, iso = p + ".d", p + ".iso"
    for q, data in LAYOUT.items():
        os.makedirs(os.path.dirname(os.path.join(d, q)), exist_ok=True)
        open(os.path.join(d, q), "wb").write(data)
    sh("xorriso", "-as", "mkisofs", "-hfsplus", "-o", iso, d)
    raw = open(iso, "rb").read()
    head = raw.index(b"H+\0\x04")
    with open(p, "r+b") as f:
        f.seek(10 * MB)
        f.write(raw[head - 1024:])
    shutil.rmtree(d)
    os.remove(iso)


@scenario(1, 1, 1)
def lost_partition_table(p):
    """Two partitions, then the table is wiped."""
    size = os.path.getsize(p)
    a, b = blank("part_a", 100), blank("part_b", 80)
    ntfs_deleted_base(a)
    with open(p, "r+b") as f:
        for off, part in ((MB, a), (110 * MB, b)):
            f.seek(off)
            with open(part, "rb") as g:
                shutil.copyfileobj(g, f)
        f.truncate(size)


def measure(p, name, out, mode):
    ses = out + ".salvor"
    sh(CLI, "scan", p, "--session", ses, *mode)
    sh(CLI, "recover", ses, out, "--keep-duplicates")
    return hashes(out)


def hashes(out):
    got = {}
    for d, _, fs in os.walk(out):
        for f in fs:
            q = os.path.join(d, f)
            got[os.path.relpath(q, out)] = SHA(open(q, "rb").read())
    return got


def check(name):
    f, *need = scenarios[name]
    p = blank(name, 200)
    f(p)
    got = measure(p, name, os.path.join(work, name), [])
    if name in ("fat32_deleted", "fat16_deleted"):
        # FAT destroys the first letter of short names; Salvor shows it as "_".
        for q in LAYOUT:
            d, _, b = q.rpartition("/")
            if q not in got and f"{d}/_{b[1:]}" in got:
                got[q] = got.pop(f"{d}/_{b[1:]}")
    named = [q for q, d in LAYOUT.items() if got.get(q) == SHA(d)]
    have = set(got.values())
    leaf = [q for q, d in LAYOUT.items() if any(os.path.basename(g) == os.path.basename(q) and h == SHA(d) for g, h in got.items())]
    missing = [os.path.basename(q) for q, d in LAYOUT.items() if SHA(d) not in have]
    n = len(LAYOUT)
    if name == "fragments":
        missing = [q for q in SPLIT if SHA(FILES[q]) not in have]
        named, leaf, n = [], [], len(SPLIT)
    if name == "fat16_fragmented":
        good = [q for q in PICTURES if any(got.get(x) == SHA(FILES[q]) for x in (q, "_" + q[1:]))]
        missing = [q for q in PICTURES if q not in good]
        named, leaf, n = good, good, len(PICTURES)
    ok = all(k >= w * n for k, w in zip((len(named), len(leaf), n - len(missing)), need))
    wanted = {SHA(d) for d in LAYOUT.values()}
    extra = sum(h not in wanted for q, h in got.items() if not q.startswith(("old/", "salvor-report")))
    line = f"{'ok  ' if ok else 'FAIL'} {name:26} path+name {len(named):2}/{n}  name {len(leaf):2}/{n}  content {n - len(missing):2}/{n}  other {extra:3}"
    if missing:
        line += f"  missing: {', '.join(missing[:9])}"
    if "--photorec" in sys.argv:
        d = os.path.join(work, name + "-photorec")
        os.makedirs(d)
        subprocess.run(["photorec", "/log", "/d", d + "/r", "/cmd", p, "partition_none,options,paranoid,wholespace,search"],
                       cwd=d, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, stdin=subprocess.DEVNULL, timeout=120)
        pr = set(hashes(d).values())
        line += f"  | photorec content {sum(SHA(x) in pr for x in LAYOUT.values())}/{n}"
        shutil.rmtree(d)
    if ok:
        os.remove(p)
    return ok, line


def guarded(name):
    try:
        return check(name)
    except Exception as e:
        return False, f"FAIL {name}: {e}"


if __name__ == "__main__":
    failed = 0
    with ThreadPoolExecutor(4) as ex:
        for ok, line in ex.map(guarded, args or scenarios):
            print(line, flush=True)
            failed += not ok
    if failed:
        print(f"{failed} failed; images kept in {work}")
    else:
        shutil.rmtree(work)
    sys.exit(bool(failed))
