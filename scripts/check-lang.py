"""Every text in the pages has an Indonesian entry in web/drive/lang.js, or in lang-drive.js if the page loads it."""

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
    r"|\.jalantol-trash|:port|Thumbs\.db|\w+/|Ctrl K)$"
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


def words(name):
    script = (ROOT / "web/drive" / name).read_text(encoding="utf-8")
    return {k.replace('\\"', '"') for k in re.findall(r'^\s*"((?:[^"\\]|\\.)+)":', script, flags=re.M)}


def main():
    missing = []
    for page in PAGES:
        source = (ROOT / page).read_text(encoding="utf-8")
        known = set().union(*(words(name) for name in ("lang.js", "lang-drive.js") if name + '"' in source))
        missing += [f"{page}: {text}" for text in dict.fromkeys(texts(page)) if text not in known]
    print("\n".join(missing))
    if missing:
        sys.exit(f"{len(missing)} texts have no Indonesian entry")


if __name__ == "__main__":
    main()
