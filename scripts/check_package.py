#!/usr/bin/env python3
"""Static package checks. This is NOT a Rust parser, compiler, or test runner."""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import re
import tomllib

EXCLUDED = {"target", ".git", "__pycache__"}
AGENT_TRANSIENT = {".cache", "runtime", "tmp"}
AGENT_MARKDOWN_ARCHIVES = {"plans", "reviews"}
# Match complete character literals so lifetimes still expose subsequent delimiters.
RUST_TOKEN = re.compile(
    r'//|/\*|b?r(?P<hashes>#*)"|"|'
    r"'(?:\\(?:u\{[0-9A-Fa-f_]+\}|x[0-9A-Fa-f]{2}|.)|[^'\\\n])'|"
    r"[(){}\[\]]"
)


def files(root: Path, suffix: str) -> list[Path]:
    candidates = []
    for directory, names, filenames in os.walk(root):
        parent = Path(directory)
        excluded = EXCLUDED | AGENT_TRANSIENT if parent == root / ".agent" else EXCLUDED
        names[:] = [name for name in names if name not in excluded]
        candidates.extend(parent / name for name in filenames if name.endswith(suffix))
    return sorted(candidates)


def active_markdown(path: Path, root: Path) -> bool:
    """Exclude append-only agent history from current-document link checks."""
    parts = path.relative_to(root).parts
    return not (
        len(parts) > 1
        and parts[0] == ".agent"
        and parts[1] in AGENT_MARKDOWN_ARCHIVES
    )


def rust_delimiters(text: str) -> str | None:
    """Balance punctuation while skipping comments/literals, not Rust grammar."""
    stack: list[tuple[str, int]] = []
    pairs = {")": "(", "]": "[", "}": "{"}
    i = 0
    while token := RUST_TOKEN.search(text, i):
        value = token[0]
        i = token.end()
        if value == "//":
            end = text.find("\n", i)
            i = len(text) if end < 0 else end + 1
            continue
        if value == "/*":
            depth = 1
            while i < len(text) and depth:
                if text.startswith("/*", i):
                    depth += 1
                    i += 2
                elif text.startswith("*/", i):
                    depth -= 1
                    i += 2
                else:
                    i += 1
            if depth:
                return "unterminated block comment"
            continue
        if token["hashes"] is not None:
            end_marker = '"' + token["hashes"]
            end = text.find(end_marker, i)
            if end < 0:
                return "unterminated raw string"
            i = end + len(end_marker)
            continue
        if value == '"':
            closed = False
            while i < len(text):
                if text[i] == "\\":
                    i += 2
                elif text[i] == '"':
                    i += 1
                    closed = True
                    break
                else:
                    i += 1
            if not closed:
                return "unterminated string"
            continue
        if value in "([{":
            stack.append((value, token.start()))
        elif value in pairs:
            if not stack or stack[-1][0] != pairs[value]:
                return f"unmatched {value!r} at line {text.count(chr(10), 0, i) + 1}"
            stack.pop()
    if stack:
        value, position = stack[-1]
        return f"unclosed delimiter {(value, text.count(chr(10), 0, position) + 1)}"
    return None


def check(root: Path) -> dict[str, object]:
    failures: list[str] = []
    manifests = files(root, ".toml")
    for path in manifests:
        try:
            tomllib.loads(path.read_text())
        except (tomllib.TOMLDecodeError, UnicodeError) as error:
            failures.append(f"{path.relative_to(root)}: {error}")
    rust = files(root, ".rs")
    count = lines = 0
    for path in rust:
        source = path.read_text()
        lines += len(source.splitlines())
        count += len(re.findall(r"#\[(?:tokio::)?test(?:\([^]]*\))?\]", source))
        problem = rust_delimiters(source)
        if problem:
            failures.append(f"{path.relative_to(root)}: {problem}")
    link_count = 0
    markdown = [path for path in files(root, ".md") if active_markdown(path, root)]
    for path in markdown:
        for match in re.finditer(r"(?<!!)\[[^\]]+\]\(([^)]+)\)", path.read_text()):
            target = match.group(1).split("#", 1)[0]
            if not target or re.match(r"[a-zA-Z][a-zA-Z0-9+.-]*:", target):
                continue
            link_count += 1
            if not (path.parent / target).exists():
                failures.append(f"{path.relative_to(root)}: missing link target {target}")
    return {
        "kind": "static-package-inspection-not-rust-validation",
        "snapshot_date": "2026-09-07",
        "rust_files": len(rust),
        "rust_lines": lines,
        "authored_test_cases": count,
        "parsed_toml_files": len(manifests),
        "markdown_files": len(markdown),
        "checked_internal_file_links": link_count,
        "rust_delimiter_check": "lexical-only-not-grammar-or-types",
        "cargo_or_rustc_executed": False,
        "rust_tests_executed": False,
        "failures": failures,
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    result = check(args.root.resolve())
    text = json.dumps(result, indent=2) + "\n"
    print(text, end="")
    if args.output:
        args.output.write_text(text)
    return 1 if result["failures"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
