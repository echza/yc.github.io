#!/usr/bin/env python3
"""Creates a folder of genuine files in many formats, written by other programs.

Usage: corpus.py OUTDIR      Missing tools only reduce the set of formats.
"""
import bz2, gzip, io, lzma, os, random, shutil, sqlite3, subprocess, sys, tarfile, zipfile
from concurrent.futures import ThreadPoolExecutor

out = sys.argv[1]
os.makedirs(out, exist_ok=True)
rnd = random.Random(7)
P = lambda n: os.path.join(out, n)
made, skipped = [], []


def step(f):
    made.append(f)
    return f


def run(*a):
    subprocess.run(a, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


@step
def pictures():
    from PIL import Image
    im = Image.effect_mandelbrot((900, 700), (-2, -1.2, 1, 1.2), 90).convert("RGB")
    im = Image.blend(im, Image.effect_noise((900, 700), 60).convert("RGB"), 0.4)
    ex = Image.Exif()
    ex[0x0132] = "2023:07:14 18:30:05"
    im.save(P("photo exif.jpg"), quality=90, exif=ex)
    im.save(P("progressive.jpg"), quality=85, progressive=True)
    im.save(P("picture.png"))
    im.convert("P").save(P("anim.gif"), save_all=True, append_images=[im.rotate(9).convert("P")])
    im.save(P("bitmap.bmp"))
    im.save(P("scan.tif"))
    im.save(P("packed.tiff"), compression="tiff_lzw")
    im.save(P("modern.webp"))
    im.resize((64, 64)).save(P("icon.ico"), sizes=[(16, 16), (64, 64)])


@step
def documents():
    from reportlab.pdfgen import canvas
    c = canvas.Canvas(P("report.pdf"))
    for i in range(40):
        c.drawString(72, 700, f"Page {i} {rnd.random()}")
        c.showPage()
    c.save()


@step
def archives():
    blob = rnd.randbytes(150_000)
    text = "".join(f"line {i} {rnd.random()}\n" for i in range(9000)).encode()
    with zipfile.ZipFile(P("bundle.zip"), "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("a/blob.bin", blob)
        z.writestr("a/text.txt", text)
    with zipfile.ZipFile(P("mini.docx"), "w", zipfile.ZIP_DEFLATED) as z:
        z.writestr("[Content_Types].xml", "<Types/>")
        z.writestr("word/document.xml", text)
    open(P("log.gz"), "wb").write(gzip.compress(text))
    open(P("log.xz"), "wb").write(lzma.compress(text))
    open(P("log.bz2"), "wb").write(bz2.compress(text))
    for name, mode in (("tree.tar", "w"), ("tree.tar.gz", "w:gz")):
        with tarfile.open(P(name), mode) as t:
            for n, d in (("x/blob", blob), ("x/text", text)):
                i = tarfile.TarInfo(n)
                i.size = len(d)
                t.addfile(i, io.BytesIO(d))
    # Python pads to 10 KiB; the archive itself ends with two empty blocks.
    db = sqlite3.connect(P("notes.sqlite"))
    db.execute("create table t(a,b)")
    db.executemany("insert into t values(?,?)", [(i, str(rnd.random())) for i in range(5000)])
    db.commit()
    db.close()


@step
def seven():
    open(P("_tmp7"), "wb").write(rnd.randbytes(90_000))
    try:
        run("7z", "a", P("pack.7z"), P("_tmp7"))
    finally:
        os.remove(P("_tmp7"))


@step
def text():
    open(P("page.html"), "w").write("<!DOCTYPE html><html><body>" + "<p>Grüße</p>\n" * 900 + "</body></html>\n")
    open(P("drawing.svg"), "w").write('<svg xmlns="http://www.w3.org/2000/svg">' + "<path d='M0 0'/>\n" * 700 + "</svg>\n")
    open(P("contact.vcf"), "w").write("BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Ada\r\nEND:VCARD\r\n" * 60)
    open(P("letter.rtf"), "w").write(r"{\rtf1\ansi " + r"{\b Hello} World\par " * 900 + "}")


@step
def program():
    shutil.copy(shutil.which("true"), P("true.elf"))


def media(name, *args):
    @step
    def f():
        run("ffmpeg", "-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=s=320x240:d=3", "-f", "lavfi", "-i",
            "sine=d=3", *args, P(name))
    f.__name__ = name


media("clip.mp4", "-metadata", "creation_time=2022-01-02T03:04:05Z")
media("clip.mov")
media("clip.mkv")
media("clip.webm", "-c:v", "libvpx", "-c:a", "libopus")
media("clip.avi")
media("clip.flv", "-ar", "44100")
media("clip.wmv")
media("clip.mpg")
media("clip.ts")
media("song.mp3", "-vn", "-metadata", "title=Blue Song", "-metadata", "artist=Ada")
media("song.wav", "-vn")
media("song.flac", "-vn")
media("song.ogg", "-vn", "-c:a", "libvorbis")
media("song.opus", "-vn", "-c:a", "libopus")
media("song.m4a", "-vn")
media("song.aiff", "-vn")


@step
def office():
    d = P("_office")
    os.makedirs(d)
    try:
        src = os.path.join(d, "old.txt")
        open(src, "w").write("Quarterly numbers\n" * 500)
        run("soffice", f"-env:UserInstallation=file://{os.path.abspath(d)}/profile", "--headless", "--convert-to", "doc",
            "--outdir", out, src)
        run("soffice", f"-env:UserInstallation=file://{os.path.abspath(d)}/profile", "--headless", "--convert-to", "odt",
            "--outdir", out, src)
    finally:
        shutil.rmtree(d)


def guarded(f):
    try:
        f()
    except Exception as e:
        skipped.append(f"{f.__name__}: {type(e).__name__}")


with ThreadPoolExecutor(4) as ex:
    list(ex.map(guarded, made))
print(f"{len(os.listdir(out))} files; skipped: {skipped or 'none'}")
