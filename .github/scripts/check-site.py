from html.parser import HTMLParser
from pathlib import Path
import sys
from urllib.parse import unquote, urljoin, urlsplit


class Page(HTMLParser):
    def __init__(self, path):
        super().__init__()
        self.path = path
        self.ids = set()
        self.links = []
        self.feed(path.read_text(encoding="utf-8"))
        self.close()

    def handle_starttag(self, tag, attrs):
        attrs = dict(attrs)
        anchor = attrs.get("id")
        if anchor:
            if anchor in self.ids:
                raise ValueError(f"{self.path}: duplicate id {anchor!r}")
            self.ids.add(anchor)
        self.links.extend(attrs[key] for key in ("href", "src") if attrs.get(key))


def check(root):
    prefix = "/Krylite/"
    pages = {path: Page(path) for path in root.rglob("*.html")}
    for route in ("index.html", "docs/index.html", "compare/index.html"):
        primary, translated = root / route, root / "en" / route
        if primary not in pages or translated not in pages:
            raise ValueError(f"Missing bilingual page pair for {route}")
        if pages[primary].ids != pages[translated].ids:
            raise ValueError(f"Mismatched navigation anchors for {route}")

    for path, page in pages.items():
        base = prefix + path.relative_to(root).as_posix()
        for href in page.links:
            url = urlsplit(urljoin(base, href))
            if url.scheme or url.netloc:
                continue
            relative_path = unquote(url.path)
            if not relative_path.startswith(prefix):
                raise ValueError(f"{path}: {href!r} leaves the project site")
            target = (root / relative_path.removeprefix(prefix)).resolve()
            if target.is_dir():
                target /= "index.html"
            if not target.is_relative_to(root) or not target.is_file():
                raise ValueError(f"{path}: missing local target {href!r}")
            if target in pages and url.fragment and unquote(url.fragment) not in pages[target].ids:
                raise ValueError(f"{path}: missing anchor in {href!r}")
    print(f"Validated {len(pages)} pages, local assets, and bilingual anchors")


if __name__ == "__main__":
    try:
        check(Path(sys.argv[1]).resolve())
    except (OSError, ValueError) as error:
        sys.exit(str(error))
