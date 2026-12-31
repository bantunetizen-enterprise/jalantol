"""Every text in the pages has an Indonesian entry in web/drive/lang.js, or in lang-drive.js if the page loads it.

The desktop pages' scripts are read too, for whole texts they set with
`.textContent = "..."` or `make("li", "...")`: a text put together from
pieces is not checked.
"""

import html
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
PAGES = ["web/index.html", *(f"web/drive/{p}.html" for p in ("index", "send", "share", "setup", "sync"))]
# Names, code and symbols read the same in both languages.
SAME = re.compile(
    r"^(Jalantol|Google Drive( API)?|Drive|Tailscale|jalantol[\w. -]*|\.jtkit|[\W\d_]+|[A-Z]|Esc|Enter|Backspace|Ctrl\+\w"
    r"|console\.cloud\.google\.com|APIs & .*|Credentials → .*|OAuth consent screen|Desktop app|Test user"
    r"|\.jalantol-trash|:port|Thumbs\.db|\w+/|Ctrl K|⌘K)$"
)
# A whole text a desktop script shows: `.textContent = "…";`, or the text of
# `make("tag", "…")` and `line("tag", "…")`.
SHOWN = re.compile(
    r'\.textContent\s*=\s*"((?:[^"\\]|\\.)+)"\s*[;)\n]'
    r'|\b(?:make|line)\(\s*"\w+"\s*,\s*"((?:[^"\\]|\\.)+)"\s*[,)]'
)


def texts(page):
    source = (ROOT / page).read_text(encoding="utf-8")
    source = re.sub(r"<(svg|script|style)\b.*?</\1>|<!--.*?-->", "", source, flags=re.S)
    found = re.findall(r">([^<]+)<", source)
    found += re.findall(r'(?:placeholder|aria-label|title)="([^"]+)"', source)
    for text in found:
        text = " ".join(html.unescape(text).split())
        if text and not SAME.match(text):
            yield text


def scripts(page):
    """The texts the page's own desktop scripts show."""
    source = (ROOT / page).read_text(encoding="utf-8")
    for name in re.findall(r'<script src="/?([\w-]+\.js)"', source):
        path = ROOT / "web/drive" / name
        if name.startswith("lang") or not page.startswith("web/drive/") or not path.exists():
            continue
        for match in SHOWN.finditer(path.read_text(encoding="utf-8")):
            text = (match.group(1) or match.group(2)).encode().decode("unicode_escape").encode("latin-1").decode("utf-8")
            text = " ".join(text.split())
            if text and not SAME.match(text):
                yield f"{name}: {text}", text


def words(name):
    script = (ROOT / "web/drive" / name).read_text(encoding="utf-8")
    return {k.replace('\\"', '"') for k in re.findall(r'^\s*"((?:[^"\\]|\\.)+)":', script, flags=re.M)}


def forms(name):
    """The patterns of texts with a number or a name inside, as far as Python reads them."""
    script = (ROOT / "web/drive" / name).read_text(encoding="utf-8")
    found = []
    for quote, body in re.findall(r'^\s*\[\s*(["\'])(\^(?:(?!\1)[^\\]|\\.)*)\1\s*,', script, flags=re.M):
        try:
            found.append(re.compile(body.encode().decode("unicode_escape").encode("latin-1").decode("utf-8"), re.S))
        except re.error:
            pass
    return found


def known_text(text, known, patterns):
    if text in known or any(p.search(text) for p in patterns):
        return True
    # lang.js translates each part of "a · b" on its own.
    return " · " in text and all(known_text(part, known, patterns) or not re.search(r"\s", part) for part in text.split(" · "))


def main():
    missing = []
    for page in PAGES:
        source = (ROOT / page).read_text(encoding="utf-8")
        loaded = [name for name in ("lang.js", "lang-drive.js") if name + '"' in source]
        known = set().union(*(words(name) for name in loaded))
        patterns = [p for name in loaded for p in forms(name)]
        missing += [f"{page}: {text}" for text in dict.fromkeys(texts(page)) if text not in known]
        missing += [f"{page}: {where}" for where, text in dict.fromkeys(scripts(page)) if not known_text(text, known, patterns)]
    print("\n".join(missing))
    if missing:
        sys.exit(f"{len(missing)} texts have no Indonesian entry")


if __name__ == "__main__":
    main()
