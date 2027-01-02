#!/usr/bin/env python3
"""Builds the documentation site from docs/, with the Python standard library only.

    python3 site/build.py            write the site to target/site
    python3 site/build.py --serve    write it, show it on this computer and follow changes

docs/README.md is the home page and the menu: each row of its tables is an entry.
With a checkout of the client beside this one, its user guide is part of the site.
The build fails on a broken link, a page outside the index, and Markdown it does not know.
"""

import argparse
import functools
import html
import http.server
import json
import pathlib
import re
import shutil
import sys
import tempfile
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
ROOT = HERE.parent
SERVER = "https://github.com/HeyaMedia/HeyaServer/blob/main/"
CLIENT = "https://github.com/HeyaMedia/HeyaClient/blob/main/"
GUIDE = CLIENT + "docs/use.md"
ASSETS = ["style.css", "script.js", "mark.svg", "fonts"]


class Problem(Exception):
    pass


def slug(text):
    """The anchor that GitHub gives a heading."""
    text = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", text).replace("`", "").strip().lower()
    return re.sub(r"[^\w\- ]", "", text).replace(" ", "-")


def plain(text):
    text = re.sub(r"!\[[^\]]*\]\([^)]*\)", "", text)
    text = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", text)
    return re.sub(r"\*\*|`", "", text)


# --- Markdown -----------------------------------------------------------------

ITEM = re.compile(r"( {0,3})([-*]|\d+\.)( +)(?=\S)")
FENCE = re.compile(r" {0,3}```\s*([\w-]*)\s*$")
HEADING = re.compile(r"(#{1,6}) +(.+?) *#*$")
DELIMITER = re.compile(r"\|?( *:?-+:? *\|)+( *:?-+:? *)?$")


def starts_block(line):
    return bool(ITEM.match(line) or FENCE.match(line) or HEADING.match(line) or line.startswith(">"))


def indent(line):
    return len(line) - len(line.lstrip())


def cells(line):
    """The cells of a table row. A bar after a backslash does not end a cell."""
    row = line.strip().removeprefix("|").removesuffix("|")
    return [cell.strip().replace("\\|", "|") for cell in re.split(r"(?<!\\)\|", row)]


class Page:
    """One Markdown file as HTML, with its headings and the text for the search."""

    def __init__(self, source, resolve):
        self.resolve = resolve
        self.headings = []
        self.sections = []
        self.anchors = {}
        self.title = ""
        self.body = self.blocks(source.split("\n"), top=True)

    def say(self, text):
        if self.sections and text.strip():
            self.sections[-1]["text"].append(plain(text).strip())

    def inline(self, text):
        kept = []

        def keep(markup):
            kept.append(markup)
            return f"\0{len(kept) - 1}\0"

        def image(m):
            return keep(f'<img src="{html.escape(self.resolve(m[2], True))}" alt="{html.escape(m[1])}" loading="lazy">')

        def link(m):
            target = self.resolve(m[2], False)
            away = ' rel="noopener"' if target.startswith("http") else ""
            return keep(f'<a href="{html.escape(target)}"{away}>') + m[1] + keep("</a>")

        text = re.sub(r"(`+)(.+?)\1", lambda m: keep(f"<code>{html.escape(m[2].strip())}</code>"), text)
        text = re.sub(r"\\([\\`*_{}\[\]()#+\-.!|<>])", lambda m: keep(html.escape(m[1])), text)
        text = re.sub(r"<(https?://[^>\s]+)>", lambda m: f"[{m[1]}]({m[1]})", text)
        if re.search(r"</?[a-zA-Z]", text):
            raise Problem(f"HTML is not supported: {text[:80]}")
        text = re.sub(r"!\[([^\]]*)\]\(([^)\s]+)\)", image, text)
        text = re.sub(r"\[((?:[^\[\]]|\[[^\]]*\])*)\]\(([^)\s]+)\)", link, text)
        text = html.escape(text, quote=False)
        text = re.sub(r"\*\*(.+?)\*\*", r"<strong>\1</strong>", text)
        text = re.sub(r"(?<![\w*])\*([^*\s](?:[^*]*[^*\s])?)\*(?![\w*])", r"<em>\1</em>", text)
        while "\0" in text:
            text = re.sub(r"\0(\d+)\0", lambda m: kept[int(m[1])], text)
        return text

    def heading(self, level, text):
        name = slug(text)
        seen = self.anchors.get(name, 0)
        self.anchors[name] = seen + 1
        name = f"{name}-{seen}" if seen else name
        if level == 1:
            self.title = self.title or plain(text)
        self.headings.append((level, name, plain(text)))
        self.sections.append({"id": "" if level == 1 else name, "title": plain(text), "text": []})
        here = "" if level == 1 else f'<a class="anchor" href="#{name}" aria-label="Link to this section">#</a>'
        return f'<h{level} id="{name}">{self.inline(text)}{here}</h{level}>'

    def table(self, rows):
        head = cells(rows[0])
        sides = {(True, True): "center", (False, True): "right"}
        styles = [sides.get((a[0] == ":", a[-1] == ":"), "") for a in cells(rows[1])]
        styles = [f' class="{side}"' if side else "" for side in styles]

        def line(tag, found):
            if len(found) != len(head) or len(styles) != len(head):
                raise Problem(f"a table row has {len(found)} cells in place of {len(head)}: {found[0][:60]}")
            return "<tr>" + "".join(f"<{tag}{s}>{self.inline(c)}</{tag}>" for c, s in zip(found, styles)) + "</tr>"

        body = []
        for row in rows[2:]:
            found = cells(row)
            self.say(" ".join(found))
            body.append(line("td", found))
        top = f"<thead>{line('th', head)}</thead>" if any(head) else ""
        return f'<div class="table"><table>{top}<tbody>{"".join(body)}</tbody></table></div>'

    def items(self, lines, i):
        """A list from line i on: its HTML and the line after it."""
        first = ITEM.match(lines[i])
        ordered = first[2][0].isdigit()

        def same(line):
            m = ITEM.match(line)
            return m if m and m[2][0].isdigit() == ordered else None

        entries, loose = [], False
        while i < len(lines) and (m := same(lines[i])):
            width = len(m[0])
            entry = [lines[i][width:]]
            i += 1
            while i < len(lines):
                line = lines[i]
                if not line.strip():
                    after = next((x for x in lines[i:] if x.strip()), "")
                    if indent(after) < width:
                        break
                    entry.append("")
                elif indent(line) >= width:
                    entry.append(line[width:])
                elif entry[-1] and not starts_block(line):
                    entry.append(line.strip())
                else:
                    break
                i += 1
            entries.append(entry)
            after = next((j for j in range(i, len(lines)) if lines[j].strip()), None)
            if after is not None and after > i and same(lines[after]):
                loose, i = True, after
        tag = "ol" if ordered else "ul"
        begin = f' start="{int(first[2][:-1])}"' if ordered and first[2] != "1." else ""
        inner = "".join(f"<li>{self.blocks(entry, tight=not loose)}</li>" for entry in entries)
        return f"<{tag}{begin}>{inner}</{tag}>", i

    def blocks(self, lines, top=False, tight=False):
        out, i = [], 0
        while i < len(lines):
            line = lines[i]
            if not line.strip():
                i += 1
            elif m := FENCE.match(line):
                end = next((j for j in range(i + 1, len(lines)) if lines[j].strip() == "```"), None)
                if end is None:
                    raise Problem("a code block does not end")
                if m[1] == "mermaid":
                    raise Problem("Mermaid needs a program from elsewhere. Use a picture in docs/images/.")
                code = "\n".join(lines[i + 1 : end])
                self.say(code)
                out.append(f'<pre class="{m[1] or "text"}"><code>{html.escape(code)}</code></pre>')
                i = end + 1
            elif m := HEADING.match(line):
                if not top:
                    raise Problem(f"a heading stands inside a list or a quote: {line}")
                out.append(self.heading(len(m[1]), m[2]))
                i += 1
            elif line.startswith(">"):
                end = next((j for j in range(i, len(lines)) if not lines[j].startswith(">")), len(lines))
                out.append("<blockquote>" + self.blocks([re.sub("^> ?", "", x) for x in lines[i:end]]) + "</blockquote>")
                i = end
            elif i + 1 < len(lines) and "|" in line and DELIMITER.match(lines[i + 1].strip()):
                end = next((j for j in range(i + 2, len(lines)) if "|" not in lines[j]), len(lines))
                out.append(self.table(lines[i:end]))
                i = end
            elif ITEM.match(line):
                markup, i = self.items(lines, i)
                out.append(markup)
            else:
                end = i + 1
                while end < len(lines) and lines[end].strip() and not starts_block(lines[end]):
                    end += 1
                text = "\n".join(x.strip() for x in lines[i:end])
                self.say(text.replace("\n", " "))
                markup = self.inline(text)
                out.append(markup if tight else f"<p>{markup}</p>")
                i = end
        return "\n".join(out)


# --- The site -----------------------------------------------------------------


def menu(index):
    """The groups of docs/README.md: a heading, and a table whose rows link to pages."""
    groups = []
    for line in index.split("\n"):
        if m := re.match(r"## (.+)", line):
            groups.append((m[1], []))
        elif (m := re.match(r"\| \[([^\]]+)\]\(([^)]+)\)", line)) and groups:
            groups[-1][1].append((m[1], m[2]))
    return [(name, links) for name, links in groups if links]


def without_contents(source):
    """The site shows the sections of each page itself, so it leaves out the list for GitHub."""
    return re.sub(r"(?ms)^## Contents\n.*?(?=^## )", "", source)


def web(name):
    return "index.html" if name == "README.md" else name.removesuffix(".md") + ".html"


class Site:
    def __init__(self, client):
        self.out = {}
        self.pages = {}
        self.links = []
        self.problems = []
        self.client = client
        self.sources = {path.name: path for path in sorted((ROOT / "docs").glob("*.md"))}
        if client:
            self.sources["client/use.md"] = client / "docs" / "use.md"

    def known(self, target):
        """The page of this site behind a link of docs/, if there is one."""
        path = target.partition("#")[0]
        name = "client/use.md" if path == GUIDE else path
        return name if name in self.sources else None

    def resolver(self, name):
        source = self.sources[name]
        up = "../" * name.count("/")
        guide = name.startswith("client/")
        root, base = (self.client, CLIENT) if guide else (ROOT, SERVER)

        def resolve(target, picture):
            path, _, anchor = target.partition("#")
            tail = f"#{anchor}" if anchor else ""
            if path == GUIDE and self.client and not picture:
                self.links.append((name, "client/use.md", anchor))
                return up + web("client/use.md") + tail
            if target.startswith(("http:", "https:", "mailto:")):
                if picture:
                    raise Problem(f"a picture comes from elsewhere: {target}")
                return target
            file = (source.parent / path).resolve() if path else source
            if not file.exists():
                raise Problem(f"the link {target} leads nowhere")
            if picture:
                place = ("client/" if guide else "") + "images/" + file.name
                self.out[place] = file
                return up + place
            for other, path in self.sources.items():
                if path == file:
                    self.links.append((name, other, anchor))
                    return tail if other == name else up + web(other) + tail
            if not file.is_relative_to(root):
                raise Problem(f"the link {target} leaves the repository")
            return (base.replace("/blob/", "/tree/") if file.is_dir() else base) + file.relative_to(root).as_posix() + tail

        return resolve

    def build(self):
        groups = menu(self.sources["README.md"].read_text())
        order = ["README.md"]
        for _, links in groups:
            order += [name for _, target in links if (name := self.known(target)) and name not in order]
        order = list(dict.fromkeys(order))
        self.problems += [f"docs/README.md does not list {name}" for name in self.sources if name not in order]
        for name in order:
            try:
                self.pages[name] = Page(without_contents(self.sources[name].read_text()), self.resolver(name))
            except Problem as problem:
                self.problems.append(f"{name}: {problem}")
        for name, other, anchor in self.links:
            page = self.pages.get(other)
            if page and anchor and anchor not in {h[1] for h in page.headings}:
                self.problems.append(f"{name}: {other} has no section #{anchor}")
        if self.problems:
            return
        template = (HERE / "page.html").read_text()
        for at, name in enumerate(order):
            self.out[web(name)] = self.render(template, order, at, groups)
        entries = [
            {
                "url": web(name) + (f"#{section['id']}" if section["id"] else ""),
                "page": page.title,
                "title": section["title"],
                "text": " ".join(section["text"]),
            }
            for name, page in self.pages.items()
            for section in page.sections
        ]
        self.out["search.js"] = f"window.heyaSearch={json.dumps(entries, ensure_ascii=False, separators=(',', ':'))};"
        self.out |= {asset: HERE / asset for asset in ASSETS}

    def render(self, template, order, at, groups):
        name = order[at]
        page, up = self.pages[name], "../" * name.count("/")
        nav = []
        for group, links in groups:
            rows = []
            for label, target in links:
                other, anchor = self.known(target), target.partition("#")[2]
                here = ' aria-current="page"' if other == name and not anchor else ""
                place = up + web(other) + (f"#{anchor}" if anchor else "") if other else target
                rows.append(f'<li><a href="{html.escape(place)}"{here}>{html.escape(label)}</a></li>')
            nav.append(f"<section><h2>{html.escape(group)}</h2><ul>{''.join(rows)}</ul></section>")
        sections = [h for h in page.headings if h[0] in (2, 3)]
        beside = [
            f'<a class="{word.lower()}" href="{up}{web(order[i])}"><small>{word}</small>{html.escape(self.pages[order[i]].title)}</a>'
            for i, word in ((at - 1, "Previous"), (at + 1, "Next"))
            if 0 <= i < len(order)
        ]
        lead = next((text for section in page.sections for text in section["text"]), "")
        values = {
            "up": up,
            "title": html.escape(page.title),
            "description": html.escape(lead[:200]),
            "nav": "".join(nav),
            "toc": "".join(f'<li class="l{level}"><a href="#{a}">{html.escape(text)}</a></li>' for level, a, text in sections),
            "toc_hidden": "" if len(sections) > 1 and at else "hidden",
            "body": page.body,
            "beside": "".join(beside),
            "source": GUIDE if name.startswith("client/") else SERVER + "docs/" + name,
        }
        return re.sub(r"\{\{(\w+)\}\}", lambda m: values[m[1]], template)

    def write(self, folder):
        """Writes beside the old site and swaps, so that a stopped build leaves the old one."""
        if folder.exists() and any(folder.iterdir()) and not (folder / "search.js").exists():
            raise SystemExit(f"{folder} holds other files. Choose an empty folder.")
        folder.parent.mkdir(parents=True, exist_ok=True)
        fresh = pathlib.Path(tempfile.mkdtemp(prefix=".site-", dir=folder.parent))
        fresh.chmod(0o755)
        for name, content in self.out.items():
            place = fresh / name
            place.parent.mkdir(parents=True, exist_ok=True)
            if isinstance(content, str):
                place.write_text(content)
            elif content.is_dir():
                shutil.copytree(content, place)
            else:
                shutil.copyfile(content, place)
        if folder.exists():
            shutil.rmtree(folder)
        fresh.replace(folder)


def build(client, folder):
    site = Site(client)
    site.build()
    for problem in site.problems:
        print(problem, file=sys.stderr)
    if not site.problems:
        site.write(folder)
        print(f"{len(site.pages)} pages in {folder}")
    return not site.problems


def stamps(client):
    folders = [ROOT / "docs", HERE] + ([client / "docs"] if client else [])
    return {path: path.stat().st_mtime_ns for folder in folders for path in folder.rglob("*") if path.is_file()}


class Handler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def end_headers(self):
        self.send_header("Cache-Control", "no-store")
        super().end_headers()


def serve(client, folder, port):
    handler = functools.partial(Handler, directory=str(folder))
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    print(f"http://127.0.0.1:{server.server_port}/  Ctrl-C stops it.", flush=True)
    before = stamps(client)
    try:
        while True:
            time.sleep(1)
            now = stamps(client)
            if now != before:
                before = now
                build(client, folder)
    except KeyboardInterrupt:
        print()


def main():
    parser = argparse.ArgumentParser(description="Build the documentation site.")
    parser.add_argument("--serve", action="store_true", help="show the site on this computer and follow changes")
    parser.add_argument("--port", type=int, default=8070)
    parser.add_argument("--out", type=pathlib.Path, default=ROOT / "target" / "site")
    parser.add_argument("--client", type=pathlib.Path, help="a checkout of Heya Client. Default: one beside this checkout")
    options = parser.parse_args()
    beside = [options.client] if options.client else [ROOT.parent / "frontend", ROOT.parent / "HeyaClient"]
    client = next((path.resolve() for path in beside if (path / "docs" / "use.md").is_file()), None)
    if options.client and not client:
        parser.error(f"{options.client} holds no docs/use.md")
    folder = options.out.resolve()
    if not build(client, folder):
        raise SystemExit(1)
    if options.serve:
        serve(client, folder, options.port)


if __name__ == "__main__":
    main()
