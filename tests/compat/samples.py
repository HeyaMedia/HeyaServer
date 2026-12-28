#!/usr/bin/env python3
"""Build a small invented library from the synthetic clips in testdata/media.

    samples.py FOLDER [--conversion]

Films: one with separate and embedded subtitles, one in two versions, one in
HDR10. A show has two seasons and a special. The music is the test tones.
Some clips in testdata are placeholders without video and are not used here.
Ratings differ, so that an account with an age limit sees only a part.
With --conversion it has two films of a minute instead, for check_convert.py.
"""

import argparse
import pathlib
import struct
import subprocess

MEDIA = pathlib.Path(__file__).resolve().parents[2] / "testdata/media"
VIDEO, ART = MEDIA / "video", MEDIA.parent / "art"
SRT = "".join(
    f"{n + 1}\n00:00:{n * 10:02},000 --> 00:00:{n * 10 + 5:02},000\nLine {n + 1}\n\n"
    for n in range(6)
)
ASS = """[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, Alignment, Encoding
Style: Default,Arial,48,&H0000FFFF,8,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
""" + "".join(
    f"Dialogue: 0,0:00:{n * 10:02}.00,0:00:{n * 10 + 5:02}.00,Default,,0,0,0,,{{\\i1}}Styled {n + 1}\n"
    for n in range(6)
)


def ffmpeg(*args):
    subprocess.run(["ffmpeg", "-v", "error", "-nostdin", "-y", *map(str, args)], check=True)


def write(path, text):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text, encoding="utf-8")
    return path


def film(root, title, year, rating, art=None):
    folder = root / "films" / f"{title} ({year})"
    write(folder / "movie.nfo", f"""<?xml version="1.0" encoding="UTF-8"?>
<movie><title>{title}</title><year>{year}</year><premiered>{year}-03-04</premiered>
<plot>A test card.</plot><mpaa>{rating}</mpaa><genre>Test</genre><lockdata>true</lockdata>
<actor><name>Ada Sample</name><role>Card</role></actor></movie>
""")
    if art:
        for kind in ("poster", "backdrop"):
            (folder / f"{kind}.png").write_bytes((ART / f"{art}-{kind}.png").read_bytes())
    return folder / f"{title} ({year})"


def build(root):
    if root.exists() and any(root.iterdir()):
        raise SystemExit(f"{root} is not empty")
    text = write(root / ".work/a.srt", SRT), write(root / ".work/b.ass", ASS)

    name = film(root, "Blue Card", 2020, "PG", "heya-blade")
    ffmpeg("-i", VIDEO / "codec/test-h264.mp4", "-i", text[0], "-i", text[1],
           "-map", "0:v", "-map", "0:a", "-map", "0:a", "-map", "1", "-map", "2", "-c", "copy",
           "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=dan",
           "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=dan",
           "-disposition:a:1", "0", f"{name}.mkv")
    write(name.parent / f"{name.name}.de.srt", SRT)

    name = film(root, "Two Sizes", 2021, "R", "heya-office")
    for size in ("480p", "1440p"):
        ffmpeg("-i", VIDEO / f"res/test-{size}.mp4", "-c", "copy", f"{name} - {size}.mp4")

    name = film(root, "Bright Card", 2022, "PG-13")
    ffmpeg("-t", 20, "-i", VIDEO / "codec/test-h264.mp4", "-c:a", "copy",
           "-vf", "scale=640:-2,format=yuv420p10le", "-c:v", "libx265", "-preset", "ultrafast",
           "-tag:v", "hvc1", "-color_primaries", "bt2020", "-color_trc", "smpte2084",
           "-colorspace", "bt2020nc", "-x265-params",
           "log-level=error:hdr10=1:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:"
           "colormatrix=bt2020nc:max-cll=1000,400:master-display="
           "G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1)",
           f"{name}.mkv")
    write(name.parent / f"{name.name}.en.ass", ASS)

    show = root / "shows/Test Signals (2019)"
    write(show / "tvshow.nfo", """<?xml version="1.0" encoding="UTF-8"?>
<tvshow><title>Test Signals</title><year>2019</year><premiered>2019-01-01</premiered>
<plot>Tones and cards.</plot><mpaa>TV-PG</mpaa><genre>Test</genre><status>Ended</status>
<lockdata>true</lockdata></tvshow>
""")
    for season, number in ((0, 1), (1, 1), (1, 2), (1, 3), (2, 1)):
        folder = show / ("Specials" if season == 0 else f"Season {season:02}")
        name = folder / f"Test Signals (2019) - S{season:02}E{number:02}"
        write(name.with_name(name.name + ".nfo"), f"""<?xml version="1.0" encoding="UTF-8"?>
<episodedetails><title>Signal {season}.{number}</title><season>{season}</season>
<episode>{number}</episode><aired>{2019 + season}-02-{number:02}</aired>
<lockdata>true</lockdata></episodedetails>
""")
        ffmpeg("-i", VIDEO / "res/test-480p.mp4", "-c", "copy", f"{name}.mkv")

    album = root / "music/Heya Test Tones/Test Corpus"
    album.mkdir(parents=True)
    for number, (tone, kind) in enumerate(
        (("sine", "flac"), ("brown", "mp3"), ("purple", "m4a"), ("pink", "mp3")), 1
    ):
        ffmpeg("-i", MEDIA / f"audio/{tone}.{kind}", "-map", "0:a", "-c", "copy",
               "-metadata", f"track={number}", "-metadata", "album_artist=Heya Test Tones",
               "-metadata", "date=2020", album / f"{number:02} {tone}.{kind}")
    write(album / "01 sine.lrc", "[ar:Heya]\n[01:02.25]Three\n[00:01.50]One & <two>\n")
    write(album / "02 brown.lrc", "First\nSecond\n")
    ffmpeg("-f", "lavfi", "-i", "testsrc=size=600x600:rate=1", "-frames:v", "1", album / "cover.jpg")

    for path in text:
        path.unlink()
    (root / ".work").rmdir()


def bitmap_subtitle(path):
    """A white box at the bottom left from second 0 to 50, as a Blu-ray subtitle."""
    def part(at, kind, data=b""):
        return b"PG" + struct.pack(">IIBH", at * 90000, 0, kind, len(data)) + data

    x, y, width, height = 40, 400, 200, 40
    screen, window = struct.pack(">HHB", 854, 480, 0x10), struct.pack(">BBHHHH", 1, 0, x, y, width, height)
    line = bytes([0, 0xC0, width, 1, 0, 0])
    box = struct.pack(">HH", width, height) + line * height
    data = b""
    for n in range(25):
        head = screen + struct.pack(">HBBB", n, 0x80, 0, 0)
        data += (part(2 * n, 0x16, head + struct.pack(">BHBBHH", 1, 0, 0, 0, x, y)) + part(2 * n, 0x17, window)
                 + part(2 * n, 0x14, bytes([0, 0, 1, 235, 128, 128, 255]))
                 + part(2 * n, 0x15, struct.pack(">HBB", 0, 0, 0xC0) + len(box).to_bytes(3, "big") + box)
                 + part(2 * n, 0x80))
    end = screen + struct.pack(">HBBBB", 25, 0, 0, 0, 0)
    path.write_bytes(data + part(50, 0x16, end) + part(50, 0x17, window) + part(50, 0x80))
    return path


def conversion(root):
    """Three films in 480p. The first audio track is a tone, the second is silent."""
    if root.exists() and any(root.iterdir()):
        raise SystemExit(f"{root} is not empty")
    text, boxes = write(root / ".work/a.srt", SRT), bitmap_subtitle(root / ".work/b.sup")
    for title, video, rating in (("Known Card", ("libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"), "PG"),
                                 ("Foreign Card", ("mpeg2video",), "R"),
                                 ("Modern Card", ("libsvtav1", "-preset", "12", "-pix_fmt", "yuv420p10le"), "PG")):
        name = film(root, title, 2020, rating)
        ffmpeg("-f", "lavfi", "-i", "testsrc=size=854x480:rate=24", "-f", "lavfi", "-i", "sine=440",
               "-f", "lavfi", "-i", "anullsrc=cl=stereo", "-i", text, "-i", boxes,
               "-map", "0", "-map", "1", "-map", "2", "-map", "3", "-map", "4", "-t", 60,
               "-c:v", *video, "-b:v", "1500k", "-g", 48, "-c:a:0", "ac3", "-c:a:1", "aac", "-c:s", "copy",
               "-metadata:s:a:0", "language=eng", "-metadata:s:a:1", "language=dan", f"{name}.mkv")
        write(name.parent / f"{name.name}.de.srt", SRT)
    for folder in ("shows", "music"):
        (root / folder).mkdir()
    for path in (text, boxes):
        path.unlink()
    (root / ".work").rmdir()


if __name__ == "__main__":
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("folder", type=pathlib.Path)
    p.add_argument("--conversion", action="store_true")
    args = p.parse_args()
    (conversion if args.conversion else build)(args.folder)
