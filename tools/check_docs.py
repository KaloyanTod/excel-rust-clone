"""Checks that the documentation still matches the code. CI runs it.

1. Every relative link in a .md file leads to a file, and every #anchor to a heading.
2. In a link such as [`Engine::poll`](../crates/.../mod.rs), `poll` is defined in that file.
3. Every source file is linked from docs/modules.

Usage: python tools/check_docs.py
"""

import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LINK = re.compile(r"\[([^\]]*)\]\(([^)\s]+)\)")


def tracked(*patterns):
    """Files known to git, plus new ones that are not ignored."""
    command = ["git", "ls-files", "--cached", "--others", "--exclude-standard", *patterns]
    lines = subprocess.run(command, cwd=ROOT, capture_output=True, text=True, check=True).stdout
    return sorted({ROOT / line for line in lines.splitlines() if (ROOT / line).exists()})


def anchors(text):
    """The anchors GitHub gives the headings of a page."""
    headings = re.findall(r"^#+ +(.*)$", re.sub(r"```.*?```", "", text, flags=re.S), flags=re.M)
    return {re.sub(r"[^\w\- ]", "", h.lower()).strip().replace(" ", "-") for h in headings}


def defines(source, name):
    """Whether Rust source defines an item, method or enum variant called `name`."""
    item = rf"\b(fn|struct|enum|trait|type|const|static|mod)\s+{name}\b"
    return re.search(item, source) or re.search(rf"^\s+{name}\s*[,({{]", source, flags=re.M)


def main():
    problems, documented = [], set()
    for page in tracked("*.md"):
        text = re.sub(r"```.*?```", "", page.read_text(encoding="utf-8"), flags=re.S)
        for label, target in LINK.findall(text):
            if re.match(r"[a-z]+:", target):
                continue  # a web address
            path, _, anchor = target.partition("#")
            file = (page.parent / path).resolve() if path else page
            where = f"{page.relative_to(ROOT).as_posix()}: [{label}]({target})"
            if not file.exists():
                problems.append(f"{where}: no such file")
                continue
            if anchor and file.suffix == ".md":
                if anchor not in anchors(file.read_text(encoding="utf-8")):
                    problems.append(f"{where}: no such heading")
            if file.suffix == ".rs":
                if page.parent == ROOT / "docs" / "modules":
                    documented.add(file)
                symbol = re.fullmatch(r"`(?:\w+::)*(\w+)`", label)
                if symbol and not defines(file.read_text(encoding="utf-8"), symbol[1]):
                    problems.append(f"{where}: `{symbol[1]}` is not defined there")
    for source in tracked("crates/*.rs"):
        if source not in documented:
            problems.append(f"{source.relative_to(ROOT).as_posix()}: not linked from docs/modules")
    print("\n".join(problems) or "The documentation matches the code.")
    return bool(problems)


if __name__ == "__main__":
    sys.exit(main())
