#!/usr/bin/env python3
"""Build the documentation site into target/site with mdBook.

Copies docs/ without docs/superpowers (internal plans), the site's own pages
(SUMMARY.md, index.md) and the top-level CHANGELOG, ROADMAP, CONTRIBUTING and
DISCLAIMER into target/site-src, rewrites links that point outside docs/ (the
pictures that pages use are copied, project pages become site pages, source
files link to GitHub), then runs `mdbook build site`. The changelog page also
has the entries of changelog.d/, and a page that SUMMARY.md does not name is
put at the end of the menu. The build fails when a link of the site leads to
nothing.

Every built HTML page gets a banner saying the docs describe the next version
and naming the latest release, read from the newest released section
of CHANGELOG.md (the Markdown copies for AI assistants have no banner).

After a build it also writes, for AI assistants (https://llmstxt.org):
- `llms.txt` — what StockWise is and the docs pages
- `llms-full.txt` — every page in one Markdown file
- `<page>.md` next to each `<page>.html`, the Markdown the links point to

Usage: python3 site/build.py [--serve]   (needs mdBook on PATH)
"""

import posixpath
import re
import shutil
import subprocess
import sys
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parent.parent
SRC = ROOT / "target" / "site-src"
THEME = ROOT / "target" / "site-theme"
OUT = ROOT / "target" / "site"
REPO = "https://github.com/iamsaquib8/stockwise"
SITE_URL = "https://iamsaquib8.github.io/stockwise/"

# Top-level project files published as site pages.
PROJECT_PAGES = {
    "CHANGELOG.md": "changelog.md",
    "ROADMAP.md": "roadmap.md",
    "CONTRIBUTING.md": "contributing.md",
    "DISCLAIMER.md": "disclaimer.md",
}

# Plans, specs and research: not for users, so links to them lead to GitHub.
INTERNAL = "docs/superpowers/"

RELEASE_HEADING = re.compile(r"^## \[(\d+\.\d+\.\d+)\]", re.MULTILINE)


def latest_release(changelog: str) -> str | None:
    """The newest released version in a changelog ("0.8.0"), skipping [Unreleased]."""
    m = RELEASE_HEADING.search(changelog)
    return m.group(1) if m else None


def banner_html(version: str, to_root: str = "") -> str:
    """The version banner shown at the top of every page."""
    return (
        '<div class="docs-version-banner">'
        f"These pages describe the next version, which is on <code>main</code>. The latest release is "
        f'<a href="{REPO}/releases/tag/v{version}">v{version}</a>: see '
        f'<a href="{to_root}changelog.html#unreleased">what it does not have yet</a>.</div>'
    )


def add_banner(html: str, version: str, to_root: str = "") -> str:
    """`html` with the banner right after its opening <main> tag (once)."""
    if "docs-version-banner" in html:
        return html
    return html.replace("<main>", "<main>" + banner_html(version, to_root), 1)


def add_banners() -> int:
    """Put the banner on every built page; returns how many pages got it."""
    version = latest_release((ROOT / "CHANGELOG.md").read_text())
    if version is None:
        print("warning: no released version in CHANGELOG.md, so no version banner", file=sys.stderr)
        return 0
    count = 0
    for page in OUT.rglob("*.html"):
        text = page.read_text()
        # 404.html is shown at any address, so its links start at the root of the site.
        to_root = SITE_URL if page.name == "404.html" else "../" * (len(page.relative_to(OUT).parts) - 1)
        new = add_banner(text, version, to_root)
        if new != text:
            page.write_text(new)
            count += 1
    return count


def with_fragments(changelog: str, entries: str) -> str:
    """`changelog` with `entries`, those of changelog.d/, as its [Unreleased] section."""
    return re.sub(
        r"^## \[Unreleased\]\n.*?(?=^## \[)",
        lambda _: f"## [Unreleased]\n\n{entries.strip()}\n\n",
        changelog,
        count=1,
        flags=re.MULTILINE | re.DOTALL,
    )


def unreleased_entries() -> str:
    command = [sys.executable, str(ROOT / "scripts" / "changelog.py"), "preview", "--notes"]
    return subprocess.run(command, check=True, capture_output=True, text=True).stdout


LINK = re.compile(r"(!?\[[^\]]*\]\()([^)\s]+)((?:\s+\"[^\"]*\")?\))")


def heading_ids(markdown: str) -> set[str]:
    """The anchors of a page's headings, as GitHub and mdBook make them."""
    ids: set[str] = set()
    for heading in re.findall(r"^#{1,6} +(.+?)\s*$", markdown, re.MULTILINE):
        name = re.sub(r"[^\w\- ]", "", plain(heading).lower()).replace(" ", "-")
        number, unique = 0, name
        while unique in ids:
            number += 1
            unique = f"{name}-{number}"
        ids.add(unique)
    return ids


def site_target(path_from_root: str, old: bool = False) -> str:
    """Where a link to `path_from_root` (relative to the repo root) goes on the site.
    `old` is for changelog entries: their pages and headings may be gone by now."""
    path, _, frag = path_from_root.partition("#")
    anchor = f"#{frag}" if frag else ""
    if path in PROJECT_PAGES:
        return PROJECT_PAGES[path] + anchor
    if path.startswith("docs/") and not path.startswith(INTERNAL):
        page = ROOT / path
        if not page.exists() or (old and frag and frag not in heading_ids(page.read_text())):
            return f"{REPO}/blob/v0.8.2/{path}{anchor}"
        return path[len("docs/"):] + anchor
    if path.startswith("assets/"):
        return path + anchor
    kind = "tree" if path.endswith("/") or "." not in Path(path).name else "blob"
    return f"{REPO}/{kind}/main/{path}{anchor}"


def rewrite(text: str, base: str, old: bool = False) -> str:
    """Rewrite relative links in a page that lives in the folder `base` of the repo
    ("docs" or a folder in it for docs pages, "" for top-level files)."""
    folder = base.removeprefix("docs").strip("/")

    def fix(m: re.Match) -> str:
        url = m.group(2)
        if re.match(r"^[a-z]+:|^#|^/", url):
            return m.group(0)
        path, hash_, frag = url.partition("#")
        from_root = posixpath.normpath(posixpath.join(base, path)) + ("/" if path.endswith("/") else "")
        target = site_target(from_root + hash_ + frag, old)
        if folder and not target.startswith("https:"):
            target = posixpath.relpath(target, folder)
        return m.group(1) + target + m.group(3)

    return LINK.sub(fix, text)


def docs_pages() -> list[Path]:
    """Every user-facing page under docs/."""
    pages = (ROOT / "docs").rglob("*.md")
    return sorted(p for p in pages if not p.relative_to(ROOT).as_posix().startswith(INTERNAL))


def complete_menu(summary: str, pages: dict[str, str]) -> str:
    """`summary` with an entry for each of `pages` (file: Markdown) that it does not name."""
    named = set(re.findall(r"\]\(([^)]+\.md)\)", summary))
    missing = [name for name in pages if name not in named]
    if not missing:
        return summary
    lines = []
    for name in missing:
        print(f"note: site/SUMMARY.md does not name {name}, so it is at the end of the menu", file=sys.stderr)
        title = re.search(r"^# +(.+?)\s*$", pages[name], re.MULTILINE)
        lines.append(f"- [{plain(title[1]).replace('`', '') if title else name}]({name})")
    return summary.rstrip() + "\n\n# More\n\n" + "\n".join(lines) + "\n"


def dead_links() -> list[str]:
    """Links and pictures of the built site that lead to nothing."""
    texts = {p.resolve(): p.read_text() for p in OUT.rglob("*.html") if p.name not in ("print.html", "toc.html", "404.html")}
    ids = {page: set(re.findall(r'\bid="([^"]+)"', text)) for page, text in texts.items()}
    dead = []
    for page, text in texts.items():
        for url in sorted(set(re.findall(r'\b(?:href|src)="([^"]+)"', text))):
            if re.match(r"^[a-z]+:|^/", url):
                continue
            path, _, anchor = url.partition("#")
            target = (page.parent / unquote(path)).resolve() if path else page
            if not target.exists() or (anchor and target in ids and unquote(anchor) not in ids[target]):
                dead.append(f"{page.relative_to(OUT.resolve())}: {url}")
    return dead


# Descriptions for pages whose first sentence doesn't summarize them.
DESCRIPTIONS = {
    "index.md": "What StockWise does, in one page.",
    "install.md": "How to install StockWise on macOS, Linux and Windows, and how to check a download.",
    "contributing.md": "How to build StockWise, run the checks and send a change.",
}

SUMMARY_LINK = re.compile(r"^(\s*)(?:- )?\[([^\]]+)\]\(([^)]+\.md)\)")


def summary_pages() -> list[tuple[str, str, str]]:
    """(section, title, file) for every page in SUMMARY.md, in book order."""
    pages, section = [], ""
    for line in (SRC / "SUMMARY.md").read_text().splitlines():
        if line.startswith("# ") and not line.startswith("# Summary"):
            section = line[2:].strip()
            continue
        m = SUMMARY_LINK.match(line)
        if m:
            pages.append((section, m.group(2), m.group(3)))
    return pages


def plain(md: str) -> str:
    """Markdown inline text without links, emphasis or HTML."""
    md = re.sub(r"!?\[([^\]]*)\]\([^)]*\)", r"\1", md)
    md = re.sub(r"</?(?:p|img|br|a|div|span|sup|sub|kbd|details|summary)\b[^>]*>", "", md)
    return md.replace("**", "").strip()


def summary_of(page: str) -> str:
    """The first sentence of a page's first paragraph."""
    para: list[str] = []
    in_code = False
    for line in page.splitlines():
        s = line.strip()
        if s.startswith("```"):
            in_code = not in_code
            continue
        if in_code:
            continue
        if not s:
            if para:
                break
            continue
        # Headings, tables, HTML, quotes, list items and their indented
        # continuation lines are not the opening paragraph.
        if line[0].isspace() or s.startswith(("#", "|", "<", ">", "- ", "* ", "!", "1.")):
            if para:
                break
            continue
        para.append(s)
    text = plain(" ".join(para))
    m = re.match(r"(.+?[.!?])(\s|$)", text)
    return (m.group(1) if m else text)[:240]


def without_html(md: str) -> str:
    """The landing page for readers of text: no tags and no pictures drawn in HTML."""
    md = re.sub(r"<figure>.*?</figure>\n?", "", md, flags=re.DOTALL)
    md = re.sub(r"<h1[^>]*>(.*?)</h1>", r"# \1\n", md)
    md = re.sub(r'<a [^>]*href="([^"]+)\.html"[^>]*>(.*?)</a>', r"[\2](\1.md)", md)
    md = re.sub(r"</?(?:div|p)\b[^>]*>\n?", "\n", md)
    return re.sub(r"\n{3,}", "\n\n", md).strip() + "\n"


def site_links(md: str) -> str:
    """Relative page links as absolute site URLs, for text read off-site."""

    def fix(m: re.Match) -> str:
        url = m.group(2)
        if re.match(r"^[a-z]+:|^#|^/", url):
            return m.group(0)
        path, _, frag = url.partition("#")
        if path.endswith(".md"):
            path = path[:-3] + ".html"
        return m.group(1) + SITE_URL + path + (f"#{frag}" if frag else "") + m.group(3)

    return LINK.sub(fix, md)


def mcp_tool_count() -> str:
    """The number of MCP tools, as docs/ai.md states it ("There are 35 tools");
    "the" (as in "the read-only tools") if that sentence is gone."""
    m = re.search(r"There are (\d+) tools", (ROOT / "docs" / "ai.md").read_text())
    return m.group(1) if m else "the"


def write_llms_txt() -> None:
    """llms.txt, llms-full.txt and a .md copy of every page, in the built site."""
    pages = summary_pages()
    for _, _, name in pages:
        (OUT / name).parent.mkdir(parents=True, exist_ok=True)
        text = (SRC / name).read_text()
        (OUT / name).write_text(without_html(text) if name == "index.md" else text)

    lines = [
        "# StockWise",
        "",
        "> Watch, backtest and paper-trade US and Indian (NSE/BSE) shares in a terminal; crypto "
        "works too. Each backtest is set against buy and hold. Runs on your computer: one "
        "binary, no account, no API key. The MCP server "
        f"(`stockwise mcp`) has {mcp_tool_count()} tools; orders through it are paper only.",
        "",
        "Key facts for agents:",
        "",
        "- A bare ticker is a US listing; use `RELIANCE.NS` for India and `BTC-USD` for crypto.",
        "- Add `--json` for machine-readable output.",
        "- `run --live` is refused: no command trades with real money. Never present output as financial advice.",
        "",
        "## Docs",
        "",
    ]
    for section, title, name in pages:
        if section == "Project":
            continue
        desc = DESCRIPTIONS.get(name) or summary_of((SRC / name).read_text())
        lines.append(f"- [{title}]({SITE_URL}{name}): {desc}")
    lines += [
        "",
        "## AI assistants",
        "",
        f"- [MCP and AI hosts]({SITE_URL}ai.md): tools, resources and client setup",
        f"- [Agent Skill]({REPO}/blob/main/skills/stockwise/SKILL.md): how an agent should "
        "use the CLI and the MCP server",
        f"- [MCP registry entry]({REPO}/blob/main/server.json): `io.github.iamsaquib8/stockwise`",
        "",
    ]
    lines += ["## Optional", ""]
    for section, title, name in pages:
        if section == "Project":
            desc = DESCRIPTIONS.get(name) or summary_of((SRC / name).read_text())
            lines.append(f"- [{title}]({SITE_URL}{name}): {desc}")
    (OUT / "llms.txt").write_text("\n".join(lines).rstrip() + "\n")

    full = [
        "# StockWise — full documentation",
        "",
        f"Every page of {SITE_URL} in one file, in the order of the site's table of contents.",
    ]
    for _, title, name in pages:
        full += ["", "---", "", f"<!-- {SITE_URL}{name} -->", ""]
        full.append(site_links((OUT / name).read_text()).strip())
    (OUT / "llms-full.txt").write_text("\n".join(full) + "\n")


def main() -> int:
    # OUT too: a page that is gone must not stay in a local build.
    for folder in (SRC, OUT):
        if folder.exists():
            shutil.rmtree(folder)
    (SRC / "assets").mkdir(parents=True)

    docs = {}
    for page in docs_pages():
        name = page.relative_to(ROOT / "docs").as_posix()
        docs[name] = rewrite(page.read_text(), page.parent.relative_to(ROOT).as_posix())
        (SRC / name).parent.mkdir(parents=True, exist_ok=True)
        (SRC / name).write_text(docs[name])
    shutil.copy(ROOT / "site" / "index.md", SRC / "index.md")
    (SRC / "SUMMARY.md").write_text(complete_menu((ROOT / "site" / "SUMMARY.md").read_text(), docs))
    for source, dest in PROJECT_PAGES.items():
        text = (ROOT / source).read_text()
        if source == "CHANGELOG.md":
            text = with_fragments(text, unreleased_entries())
        (SRC / dest).write_text(rewrite(text, "", old=source == "CHANGELOG.md"))
    used = {name for page in SRC.rglob("*.md") for name in re.findall(r"\bassets/([\w.-]+)", page.read_text())}
    for name in used:
        if (ROOT / "assets" / name).exists():
            shutil.copy(ROOT / "assets" / name, SRC / "assets" / name)

    THEME.mkdir(parents=True, exist_ok=True)
    shutil.copy(ROOT / "assets" / "logo.svg", THEME / "favicon.svg")

    serve = "--serve" in sys.argv
    cmd = ["mdbook", "serve" if serve else "build", str(ROOT / "site")]
    code = subprocess.call(cmd)
    if code == 0 and not serve:
        add_banners()
        write_llms_txt()
        dead = dead_links()
        if dead:
            print("links to nothing:\n  " + "\n  ".join(dead), file=sys.stderr)
            return 1
    return code


if __name__ == "__main__":
    sys.exit(main())
