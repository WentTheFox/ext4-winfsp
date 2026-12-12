#!/usr/bin/env python3
"""Build the GitHub Pages site into _site/.

The README is the single source of truth: it is rendered to HTML with
pandoc (GitHub-flavoured markdown) through docs/page-template.html at
build time — nothing is fetched at runtime. Relative links/images in the
README are rewritten to the repository, since the site is served from
_site/ rather than the repo root.
"""
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "_site"
REPO = "https://github.com/WentTheFox/ext4-winfsp"
RAW = "https://raw.githubusercontent.com/WentTheFox/ext4-winfsp/main"


def rewrite(html: str) -> str:
    def repl(m):
        attr, url = m.group(1), m.group(2)
        if url.startswith(("http://", "https://", "#", "mailto:", "data:")):
            return m.group(0)
        url = url[2:] if url.startswith("./") else url
        # Served by the site itself, not by the repository: leave alone.
        if url == "favicon.ico" or url.startswith("assets/"):
            return m.group(0)
        base = REPO + "/blob/main/" if attr == "href" else RAW + "/"
        return f'{attr}="{base}{url}"'

    return re.sub(r'(href|src)="([^"]+)"', repl, html)


def main() -> int:
    SITE.mkdir(exist_ok=True)
    subprocess.run(
        [
            "pandoc",
            "README.md",
            "--from", "gfm",
            "--to", "html5",
            "--template", "docs/page-template.html",
            "--metadata", "title=ext4-winfsp — read/write ext4 on Windows",
            "--output", str(SITE / "index.html"),
        ],
        cwd=ROOT,
        check=True,
    )
    index = SITE / "index.html"
    html = index.read_text(encoding="utf-8")
    # The template header already carries the project name as its <h1>;
    # drop the README's own top-level heading so it is not shown twice.
    html = re.sub(r'<h1[^>]*>ext4-winfsp</h1>\s*', "", html, count=1)
    index.write_text(rewrite(html), encoding="utf-8")
    shutil.copytree(ROOT / "docs" / "assets", SITE / "assets", dirs_exist_ok=True)
    shutil.copy2(ROOT / "docs" / "CNAME", SITE / "CNAME")
    shutil.copy2(ROOT / "docs" / "favicon.ico", SITE / "favicon.ico")
    print(f"built {index} ({index.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
