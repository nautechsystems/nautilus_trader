#!/usr/bin/env python3
# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
#  https://nautechsystems.io
#
#  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
#  You may not use this file except in compliance with the License.
#  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
#
#  Unless required by applicable law or agreed to in writing, software
#  distributed under the License is distributed on an "AS IS" BASIS,
#  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
#  See the License for the specific language governing permissions and
#  limitations under the License.
# -------------------------------------------------------------------------------------------------
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "pygments==2.21.0",
#   "tree-sitter==0.27.0",
#   "tree-sitter-bash==0.25.1",
#   "tree-sitter-containerfile==0.9.2",
#   "tree-sitter-rust==0.24.2",
# ]
# ///
"""
Report decorative banner comments in source and configuration files.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

import tree_sitter_bash
import tree_sitter_containerfile
import tree_sitter_rust
from pygments.lexers import get_lexer_for_filename
from pygments.lexers.sql import PostgresLexer
from pygments.token import Comment
from tree_sitter import Language
from tree_sitter import Node
from tree_sitter import Parser
from tree_sitter import Query
from tree_sitter import QueryCursor


_BANNER = re.compile(r"(?m)^(?:[^\S\n]|\u200e|\u200f)*(?://|#|--)[^\S\n]*(?:={3,}|-{3,})")
_BORDER = re.compile(r"-{3,}")
_MAKE_DEFINE = re.compile(
    r"[ \t]*(?:(?:export|override|private)[ \t]+)*define[ \t]+(?=[^ \t:=#])(?![+?!]=)",
)
_MAKE_ENDEF = re.compile(r"[ \t]*endef(?:[ \t#]|$)")
_JUPYTEXT_DELIMITERS = {"#---", "# ---"}
_COMMENT_NODES = {"block_comment", "line_comment"}
_RUST = Language(tree_sitter_rust.language())
_RUST_COMMENTS = Query(_RUST, "(line_comment) @comment")
_RUST_ATTRIBUTES = Query(_RUST, "[(attribute_item) (inner_attribute_item)] @attribute")
_BASH = Language(tree_sitter_bash.language())
_BASH_COMMENTS = Query(_BASH, "(comment) @comment")
_DOCKER = Language(tree_sitter_containerfile.language())
_DOCKER_COMMENTS = Query(_DOCKER, "(comment) @comment")


class _SqlLexer(PostgresLexer):
    def _get_lexer(self, _lang: str) -> None:
        # Leave dollar-quoted bodies intact as SQL string literals
        return None


def _main(paths: list[str]) -> int:
    failed = False

    for name in paths:
        path = Path(name)
        try:
            source = path.read_text(encoding="utf-8-sig")
        except (OSError, UnicodeError) as exc:
            sys.stderr.write(f"{path}: {exc}\n")
            return 2

        if not _BANNER.search(source):
            continue

        for number in _banner_lines(path, source):
            sys.stdout.write(f"{path}:{number}: box-style banner comment\n")
            failed = True
    return int(failed)


def _banner_lines(path: Path, source: str) -> list[int]:
    if path.suffix == ".rs":
        comments, preamble_end, exempt = _rust_comments(source)
    elif path.suffix in {".bash", ".sh"}:
        comments, preamble_end = _parsed_comments(source, _BASH, _BASH_COMMENTS)
        exempt = set()
    elif path.suffix == ".dockerfile" or path.name.startswith("Dockerfile"):
        comments, preamble_end = _parsed_comments(source, _DOCKER, _DOCKER_COMMENTS)
        exempt = set()
    else:
        comments, preamble_end = _lex_comments(path, source)
        if path.suffix == ".py":
            exempt = _jupytext_lines(comments, source)
        elif path.name == "Makefile":
            exempt = _make_definition_lines(source)
        else:
            exempt = set()

    exempt.update(_license_borders(comments, preamble_end))
    return sorted(
        number
        for number, text in comments.items()
        if text.startswith(("===", "---")) and number not in exempt
    )


def _rust_comments(source: str) -> tuple[dict[int, str], int, set[int]]:
    encoded = source.encode()
    tree = Parser(_RUST).parse(encoded)
    root = tree.root_node
    comments = _comment_nodes(encoded, root, _RUST_COMMENTS)
    preamble_nodes = _COMMENT_NODES | {"inner_attribute_item", "shebang"}
    preamble_end = _preamble_end(root, source, preamble_nodes)

    exempt: set[int] = set()

    if "rustfmt" in source:
        for node in QueryCursor(_RUST_ATTRIBUTES).captures(root).get("attribute", ()):
            attribute = node.named_child(0)
            if attribute is not None and _rustfmt_skip(attribute.children):
                exempt.update(_rustfmt_region(node))
    return comments, preamble_end, exempt


def _rustfmt_skip(nodes: list[Node]) -> bool:
    tokens = [node for node in nodes if node.type not in _COMMENT_NODES]
    if b"".join(re.sub(rb"\s+", b"", node.text or b"") for node in tokens) == b"rustfmt::skip":
        return True

    match tokens:
        case [name, arguments] if name.text == b"cfg_attr" and arguments.type == "token_tree":
            args = [arg for arg in arguments.children[1:-1] if arg.type not in _COMMENT_NODES]
        case _:
            return False

    if args and args[-1].type == ",":
        args.pop()
    commas = [index for index, arg in enumerate(args) if arg.type == ","]
    return len(commas) == 1 and _rustfmt_skip(args[commas[0] + 1 :])


def _rustfmt_region(attribute: Node) -> range:
    parent = attribute.parent
    if attribute.type == "inner_attribute_item" or parent.type in {
        "field_initializer",
        "match_arm",
        "shorthand_field_initializer",
    }:
        return range(parent.start_point.row + 1, parent.end_point.row + 2)

    sibling = attribute.next_named_sibling
    while sibling is not None and sibling.type in _COMMENT_NODES | {
        "attribute_item",
        "visibility_modifier",
    }:
        sibling = sibling.next_named_sibling

    if sibling is None:
        return range(0)
    return range(attribute.start_point.row + 1, sibling.end_point.row + 2)


def _parsed_comments(source: str, language: Language, query: Query) -> tuple[dict[int, str], int]:
    encoded = source.encode()
    tree = Parser(language).parse(encoded)
    root = tree.root_node
    return _comment_nodes(encoded, root, query), _preamble_end(root, source, {"comment"})


def _comment_nodes(source: bytes, root: Node, query: Query) -> dict[int, str]:
    lines = source.split(b"\n")
    return {
        node.start_point.row + 1: _comment_body(source[node.start_byte : node.end_byte].decode())
        for node in QueryCursor(query).captures(root).get("comment", ())
        if not lines[node.start_point.row][: node.start_point.column]
        .decode()
        .strip("\t\n\v\f\r \u0085\u200e\u200f\u2028\u2029")
    }


def _preamble_end(root: Node, source: str, preamble_nodes: set[str]) -> int:
    return next(
        (node.start_point.row for node in root.named_children if node.type not in preamble_nodes),
        source.count("\n") + 1,
    )


def _lex_comments(path: Path, source: str) -> tuple[dict[int, str], int]:
    if path.name == "CODEOWNERS":
        lines = source.split("\n")
        comments = {
            number: _comment_body(line.lstrip())
            for number, line in enumerate(lines, 1)
            if line.lstrip().startswith("#")
        }
        preamble_end = next(
            (i for i, line in enumerate(lines) if line.strip() and i + 1 not in comments),
            len(lines),
        )
        return comments, preamble_end

    lexer = _SqlLexer() if path.suffix == ".sql" else get_lexer_for_filename(path.name)
    comments = {}
    preamble_end = source.count("\n") + 1
    line = 1

    for offset, token, text in lexer.get_tokens_unprocessed(source):
        if token in Comment:
            start = source.rfind("\n", 0, offset) + 1
            if not source[start:offset].strip():
                comments[line] = _comment_body(text)
        elif text.strip():
            preamble_end = min(preamble_end, line - 1)
        line += text.count("\n")
    return comments, preamble_end


def _comment_body(text: str) -> str:
    line = text.split("\n", 1)[0].lstrip()
    for marker in ("//", "#", "--"):
        if line.startswith(marker):
            return line[len(marker) :].strip()
    return ""


def _make_definition_lines(source: str) -> set[int]:
    exempt = set()
    depth = 0
    start = 0

    for number, line in enumerate(source.split("\n"), 1):
        if depth and line.startswith("\t"):
            continue

        if _MAKE_DEFINE.match(line):
            if not depth:
                start = number
            depth += 1
        elif depth and _MAKE_ENDEF.match(line):
            depth -= 1
            if not depth:
                exempt.update(range(start, number + 1))
    return exempt


def _license_borders(comments: dict[int, str], preamble_end: int) -> set[int]:
    for line, text in comments.items():
        if line > preamble_end or not text.startswith("Copyright (C) "):
            continue
        opening = comments.get(line - 1, "")
        license_found = False

        for number in range(line + 1, preamble_end + 1):
            body = comments.get(number)
            if body is None:
                break

            if _BORDER.fullmatch(body):
                if license_found and (not _BORDER.fullmatch(opening) or opening == body):
                    return {line - 1, number} if opening == body else {number}
                break
            license_found |= body.startswith("Licensed under the GNU Lesser General Public License")
            license_found |= body == "https://nautechsystems.io"
    return set()


def _jupytext_lines(comments: dict[int, str], source: str) -> set[int]:
    lines = source.split("\n")
    for number, text in comments.items():
        if text != "---" or lines[number - 1].rstrip() not in _JUPYTEXT_DELIMITERS:
            continue
        closing = number + 1
        metadata = set()
        while closing in comments and lines[closing - 1].rstrip() not in _JUPYTEXT_DELIMITERS:
            metadata.add(comments[closing])
            closing += 1

        if comments.get(closing) == "---" and {"jupyter:", "jupytext:"} <= metadata:
            return set(range(number, closing + 1))
    return set()


if __name__ == "__main__":
    sys.exit(_main(sys.argv[1:]))
