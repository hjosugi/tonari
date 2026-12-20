"""Write a single offline HTML document to stdout, including the Japanese audio.

    python3 docs/display-guide/export.py > tonari-display-guide.html
"""

from base64 import b64encode
from pathlib import Path
import sys


def replace_once(document, marker, replacement):
    if document.count(marker) != 1:
        raise ValueError(f"Expected one {marker!r} in index.html")
    return document.replace(marker, replacement)


root = Path(__file__).resolve().parent
html = (root / "index.html").read_text(encoding="utf-8")
css = (root / "style.css").read_text(encoding="utf-8")
html = replace_once(html, '<link rel="stylesheet" href="style.css">', f"<style>{css}</style>")

# Inline scripts have no defer behavior. Insert them after the DOM instead.
scripts = []
for filename in ["data.js", "guide.js"]:
    html = replace_once(html, f'<script defer src="{filename}"></script>', "")
    scripts.append((root / filename).read_text(encoding="utf-8"))
scripts.append("document.querySelector('a[download]').href = document.getElementById('audio').src;")
bundle = "\n".join(scripts)
html = replace_once(html, "</body>", f"<script>{bundle}</script>\n</body>")

audio = (root / "guide-ja.mp3").read_bytes()
if not audio:
    raise ValueError("guide-ja.mp3 is empty")
mp3 = b64encode(audio).decode("ascii")
html = replace_once(html, 'src="guide-ja.mp3"', f'src="data:audio/mpeg;base64,{mp3}"')
html = replace_once(html, 'href="guide-ja.mp3"', 'href="#audio"')
sys.stdout.buffer.write(html.encode("utf-8"))
