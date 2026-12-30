#!/usr/bin/env python3
"""List template texts that a language catalogue does not translate. Fails when there are any.

Usage: scripts/i18n-missing.py [language tag, default id-ID]
"""
import html
import pathlib
import re
import sys
from html.parser import HTMLParser

ROOT = pathlib.Path(__file__).resolve().parent.parent
READ = {"title", "aria-label", "placeholder", "alt"}
KEPT = {"script", "style", "pre", "code", "textarea"}
VOID = {"area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source", "track", "wbr", "param"}


class Texts(HTMLParser):
    def __init__(self):
        super().__init__()
        self.open = []
        self.found = []

    def add(self, text):
        # A `{% %}` block ends a text, as what it wraps may be left out.
        for part in text.split("\0"):
            part = " ".join(part.split())
            # A page titled with a name keeps it, so there is no pattern for those.
            if part in ("{} | Zenith", 'translate="no"'):
                continue
            if re.search("[A-Za-z]{2}", part.replace("{}", "")):
                self.found.append(part)

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        kept = bool(self.open and self.open[-1][1]) or attrs.get("translate") == "no"
        if not kept:
            caption = tag == "input" and attrs.get("type") in ("submit", "button", "reset")
            for name, value in attrs.items():
                if value and (name in READ or caption and name == "value"):
                    self.add(value)
        if tag not in VOID:
            self.open.append((tag, kept or tag in KEPT))

    def handle_endtag(self, tag):
        for at in range(len(self.open) - 1, -1, -1):
            if self.open[at][0] == tag:
                del self.open[at:]
                return

    def handle_data(self, data):
        if not (self.open and self.open[-1][1]):
            self.add(data)


def texts(path):
    source = path.read_text()
    source = re.sub(r"\{#.*?#\}", "", source, flags=re.S)
    source = re.sub(r"\{\{.*?\}\}", "{}", source, flags=re.S)
    source = re.sub(r"\{%.*?%\}", "\0", source, flags=re.S)
    parser = Texts()
    parser.feed(source)
    return parser.found


def main():
    tag = sys.argv[1] if len(sys.argv) > 1 else "id-ID"
    lines = (ROOT / "src/ui/i18n" / f"{tag}.tsv").read_text().splitlines()
    known = {" ".join(line.split("\t")[0].split()) for line in lines if "\t" in line and not line.startswith("#")}
    missing = {}
    for path in sorted((ROOT / "templates").rglob("*.html")):
        for text in texts(path):
            if text not in known:
                missing.setdefault(text, path.name)
    for text, name in missing.items():
        print(f"{name}\t{text}")
    print(f"{len(missing)} template texts have no {tag} translation", file=sys.stderr)
    sys.exit(bool(missing))


if __name__ == "__main__":
    main()
