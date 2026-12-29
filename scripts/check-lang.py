"""Every text in the translated pages has an Indonesian entry in web/drive/lang.js."""

import html
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
PAGES = ["web/index.html", "web/drive/send.html", "web/drive/share.html", "web/drive/setup.html"]
# Names, code and symbols read the same in both languages.
SAME = re.compile(r"^(Jalantol|Google Drive|Drive|jalantol[\w. ]*|\.jtkit|[\W\d_]+)$")


def texts(page):
    source = (ROOT / page).read_text(encoding="utf-8")
    source = re.sub(r"<(svg|script|style)\b.*?</\1>|<!--.*?-->", "", source, flags=re.S)
    found = re.findall(r">([^<]+)<", source)
    found += re.findall(r'(?:placeholder|aria-label|title)="([^"]+)"', source)
    for text in found:
        text = " ".join(html.unescape(text).split())
        if text and not SAME.match(text):
            yield text


def main():
    script = (ROOT / "web/drive/lang.js").read_text(encoding="utf-8")
    known = {k.replace('\\"', '"') for k in re.findall(r'^\s*"((?:[^"\\]|\\.)+)":', script, flags=re.M)}
    missing = [f"{page}: {text}" for page in PAGES for text in dict.fromkeys(texts(page)) if text not in known]
    print("\n".join(missing))
    if missing:
        sys.exit(f"{len(missing)} texts have no Indonesian entry in web/drive/lang.js")


if __name__ == "__main__":
    main()
