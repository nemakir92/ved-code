#!/usr/bin/env python3
"""Build the V-max website into _site/: the landing page at / and the docs under /docs/.

    python3 web/build.py            # build _site/ (needs: pip install mkdocs-material)
    python3 web/build.py --serve    # preview the docs with live reload (mkdocs serve)
    python3 web/build.py --preview  # build, then serve _site/ on http://127.0.0.1:8000

The docs come from docs/, plus a user guide made from README.md and the changelog from
CHANGELOG.md. Links between them are rewritten for the site, and links to other files in the
repository point to GitHub.
"""
import html
import os
import posixpath
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
WEB = os.path.join(ROOT, "web")
SRC = os.path.join(ROOT, "build", "docs-src")
OUT = os.path.join(ROOT, "_site")
REPO = "https://github.com/nemakir92/vmax"

# repository file -> page in the docs
PAGES = {"README.md": "user-guide.md", "CHANGELOG.md": "changelog.md"}

LINK = re.compile(r"(\]\()([^)\s]+)((?:\s+\"[^\"]*\")?\))")
FENCE = re.compile(r"^(```|~~~)", re.M)


def rewrite_target(target: str, src: str, dst: str) -> str:
    """Point a link written in repository file `src` at the right place from docs page `dst`."""
    if re.match(r"^[a-z][a-z0-9+.-]*:", target, re.I) or target.startswith(("#", "/")):
        return target
    path, _, anchor = target.partition("#")
    anchor = "#" + anchor if anchor else ""
    repo_path = posixpath.normpath(posixpath.join(posixpath.dirname(src), path))
    if repo_path in PAGES:
        page = PAGES[repo_path]
    elif repo_path.startswith("docs/") and os.path.exists(os.path.join(ROOT, repo_path)):
        page = repo_path[len("docs/"):]
    else:
        kind = "tree" if os.path.isdir(os.path.join(ROOT, repo_path)) else "blob"
        return f"{REPO}/{kind}/main/{repo_path}{anchor}"
    return posixpath.relpath(page, posixpath.dirname(dst) or ".") + anchor


def rewrite_links(text: str, src: str, dst: str) -> str:
    # Leave fenced code blocks alone.
    parts = re.split(r"(^(?:```|~~~).*?^(?:```|~~~)[^\n]*$)", text, flags=re.M | re.S)
    for i in range(0, len(parts), 2):
        parts[i] = LINK.sub(
            lambda m: m.group(1) + rewrite_target(m.group(2), src, dst) + m.group(3), parts[i]
        )
    return "".join(parts)


def read(path: str) -> str:
    with open(os.path.join(ROOT, path), encoding="utf-8") as f:
        return f.read()


def write(path: str, text: str) -> None:
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        f.write(text)


def prepare_docs() -> None:
    shutil.rmtree(SRC, ignore_errors=True)
    shutil.copytree(os.path.join(ROOT, "docs"), SRC)
    for name in ("logo.svg", "favicon.svg"):
        shutil.copy(os.path.join(WEB, "assets", name), os.path.join(SRC, "assets", name))
    for dirpath, _, files in os.walk(SRC):
        for f in files:
            if f.endswith(".md"):
                p = os.path.join(dirpath, f)
                rel = os.path.relpath(p, SRC).replace(os.sep, "/")
                with open(p, encoding="utf-8") as fh:
                    text = fh.read()
                write(p, rewrite_links(text, "docs/" + rel, rel))
    # User guide: the README, without its title line.
    readme = re.sub(r"\A# .*\n", "", read("README.md"), count=1)
    write(
        os.path.join(SRC, "user-guide.md"),
        "# User guide\n" + rewrite_links(readme, "README.md", "user-guide.md"),
    )
    changelog = rewrite_links(read("CHANGELOG.md"), "CHANGELOG.md", "changelog.md")
    if not changelog.lstrip().startswith("# "):
        changelog = "# Changelog\n\n" + changelog
    write(os.path.join(SRC, "changelog.md"), changelog)


def slug(s: str) -> str:
    """Python-Markdown's default heading id."""
    s = re.sub(r"[^\w\s-]", "", s).strip().lower()
    return re.sub(r"[-\s]+", "-", s)


def inline_md(s: str) -> str:
    s = html.escape(s.replace("**", "").strip())
    return re.sub(r"`([^`]+)`", r"<code>\1</code>", s)


def news(n: int = 4) -> tuple[str, str]:
    """The latest releases from CHANGELOG.md, as list items, and the newest version."""
    items, version = [], ""
    for m in re.finditer(r"^## (\S+)([^\n]*)\n(.*?)(?=^## |\Z)", read("CHANGELOG.md"), re.M | re.S):
        ver, rest, body = m.group(1), m.group(2), m.group(3)
        if "cloud" in rest:
            continue
        version = version or ver
        # The first entry, with its wrapped lines joined, cut to its first sentence.
        lines = [ln for ln in body.splitlines()]
        start = next((i for i, ln in enumerate(lines) if ln.strip()), 0)
        block = [lines[start]] if lines else [""]
        for ln in lines[start + 1:]:
            if not ln.strip() or re.match(r"\s*[-*] ", ln) or ln.startswith("**"):
                break
            block.append(ln.strip())
        first = re.sub(r"^[-*]\s+", "", " ".join(b.strip() for b in block))
        first = re.split(r"(?<=[.!?])\s", first, maxsplit=1)[0]
        if len(first) > 96:
            first = first[:93].rsplit(" ", 1)[0] + "…"
        anchor = slug(ver + rest)
        items.append(
            f'<li><a href="docs/changelog/#{anchor}"><span class="tag">v{html.escape(ver)}</span>'
            f"<span>{inline_md(first)}</span></a></li>"
        )
        if len(items) == n:
            break
    return "\n".join(items), version


def build_landing() -> None:
    for name in ("style.css", "site.js", "theme.js"):
        shutil.copy(os.path.join(WEB, name), os.path.join(OUT, name))
    shutil.copytree(os.path.join(WEB, "assets"), os.path.join(OUT, "assets"), dirs_exist_ok=True)
    items, version = news()
    page = read("web/index.html").replace("{{NEWS}}", items).replace("{{VERSION}}", version)
    write(os.path.join(OUT, "index.html"), page)
    write(os.path.join(OUT, "404.html"), read("web/404.html"))


def bust_caches() -> None:
    """Add ?v=<content hash> to our own stylesheets and scripts in every page, so a new version
    shows at once even though browsers keep these files for a day."""
    import hashlib

    names = ["assets/extra.css", "style.css", "site.js", "theme.js"]
    stamp = {}
    for n in names:
        for p in (os.path.join(OUT, "docs", n), os.path.join(OUT, n)):
            if os.path.exists(p):
                with open(p, "rb") as f:
                    stamp[n] = hashlib.sha256(f.read()).hexdigest()[:10]
    for dirpath, _, files in os.walk(OUT):
        for f in files:
            if not f.endswith(".html"):
                continue
            p = os.path.join(dirpath, f)
            with open(p, encoding="utf-8") as fh:
                t = fh.read()
            new = re.sub(
                r'((?:href|src)="[^"]*?(' + "|".join(re.escape(n) for n in stamp) + r'))"',
                lambda m: f'{m.group(1)}?v={stamp[m.group(2)]}"',
                t,
            )
            if new != t:
                write(p, new)


def main() -> None:
    prepare_docs()
    mk = [sys.executable, "-m", "mkdocs"]
    if "--serve" in sys.argv:
        subprocess.run(mk + ["serve", "-f", os.path.join(ROOT, "mkdocs.yml")], check=True)
        return
    shutil.rmtree(OUT, ignore_errors=True)
    subprocess.run(mk + ["build", "--strict", "-q", "-f", os.path.join(ROOT, "mkdocs.yml")], check=True)
    # The docs' own 404 page assumes the docs are at /; the site-wide one at /404.html is used.
    os.remove(os.path.join(OUT, "docs", "404.html"))
    build_landing()
    bust_caches()
    print(f"built {os.path.relpath(OUT, os.getcwd())}/")
    if "--preview" in sys.argv:
        subprocess.run([sys.executable, "-m", "http.server", "-b", "127.0.0.1", "-d", OUT, "8000"])


if __name__ == "__main__":
    main()
