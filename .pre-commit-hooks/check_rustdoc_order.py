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
#   "markdown-it-py==4.3.0",
#   "mdit-py-plugins==0.7.0",
#   "tree-sitter==0.27.0",
#   "tree-sitter-rust==0.24.2",
# ]
# ///
"""
Report out-of-order Rustdoc sections.
"""

from __future__ import annotations

import os
import sys
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING

from markdown_it import MarkdownIt
from mdit_py_plugins.footnote import footnote_plugin
from rust_source import COMMENT_NODES
from rust_source import RUST
from rust_source import RUST_ATTRIBUTES
from rust_source import rustfmt_skip
from tree_sitter import Node
from tree_sitter import Parser
from tree_sitter import Query
from tree_sitter import QueryCursor


if TYPE_CHECKING:
    from collections.abc import Iterator


_SECTIONS = ("Errors", "Panics", "Safety", "Examples")
_SECTION_BYTES = tuple(section.encode() for section in _SECTIONS)

_DOC_COMMENTS = Query(
    RUST,
    "[(line_comment doc: (doc_comment)) (block_comment doc: (doc_comment))] @comment",
)

_ATTACHED = COMMENT_NODES | {"attribute_item", "visibility_modifier"}
_MARKDOWN = (
    MarkdownIt("commonmark", {"html": True})
    .enable(["table", "strikethrough"])
    .use(footnote_plugin, move_to_end=False)
)
_ESCAPES = {"n": "\n", "r": "\r", "t": "\t", "0": "\0", '"': '"', "'": "'", "\\": "\\"}


@dataclass
class _DocLine:
    text: str
    source_lines: tuple[int, ...]


@dataclass
class _Fragment:
    comment: bool
    lines: list[_DocLine]


def _owner(node: Node, *, inner: bool) -> Node | None:
    if inner:
        parent = node.parent
        if (
            parent is not None
            and parent.parent is not None
            and parent.parent.child_by_field_name("body") == parent
        ):
            return parent.parent
        return parent

    sibling = node.next_named_sibling
    while sibling is not None and sibling.type in _ATTACHED:
        sibling = sibling.next_named_sibling
    return sibling


def _attribute_docs(
    root: Node,
) -> tuple[dict[Node, list[tuple[int, _Fragment | None]]], set[Node]]:
    groups: dict[Node, list[tuple[int, _Fragment | None]]] = defaultdict(list)
    skipped = set()

    for node in QueryCursor(RUST_ATTRIBUTES).captures(root).get("attribute", ()):
        attribute = next(
            (child for child in node.named_children if child.type == "attribute"),
            None,
        )

        if attribute is None:
            continue
        name = attribute.named_child(0)
        if name is not None and name.text == b"doc":
            value = attribute.child_by_field_name("value")
            if value is not None:
                owner = _owner(node, inner=node.type == "inner_attribute_item")
                if owner is not None:
                    groups[owner].append((node.start_byte, _literal_fragment(value)))
        elif b"rustfmt" in (attribute.text or b"") and rustfmt_skip(attribute.children):
            owner = _owner(node, inner=node.type == "inner_attribute_item")
            if owner is not None:
                skipped.add(owner)

    return groups, skipped


def _doc_groups(root: Node) -> dict[Node, list[tuple[int, _Fragment | None]]]:
    groups, skipped = _attribute_docs(root)
    for node in QueryCursor(_DOC_COMMENTS).captures(root).get("comment", ()):
        owner = _owner(node, inner=node.child_by_field_name("inner") is not None)
        if owner is None:
            continue
        content = node.child_by_field_name("doc")
        if content is None:
            continue
        body = (content.text or b"").decode()
        lines = _numbered_lines(body, content.start_point.row + 1)
        if node.type == "block_comment":
            lines = _strip_stars(lines)
        groups[owner].append((node.start_byte, _Fragment(comment=True, lines=lines)))

    return {owner: fragments for owner, fragments in groups.items() if not _skipped(owner, skipped)}


def _skipped(owner: Node, skipped: set[Node]) -> bool:
    node: Node | None = owner
    while node is not None:
        if node in skipped or node.type in {"token_tree", "token_tree_pattern"}:
            return True
        node = node.parent
    return False


def _numbered_lines(text: str, first: int) -> list[_DocLine]:
    return [
        _DocLine(body, (line,))
        for line, body in enumerate(text.removesuffix("\n").split("\n"), start=first)
    ]


def _strip_stars(lines: list[_DocLine]) -> list[_DocLine]:
    first = 0 if lines[0].text.lstrip(" \t").startswith("*") else 1
    body = [line.text for line in lines[first:]]
    nonblank = [index for index, text in enumerate(body) if text.strip()]
    if not nonblank:
        return lines
    body = body[nonblank[0] : nonblank[-1] + 1]
    column = len(body[0]) - len(body[0].lstrip(" \t"))
    prefix = body[0][:column]
    if not all(text[column:].startswith("*") and not text[:column].strip(" \t") for text in body):
        return lines

    result = []

    for line in lines:
        content = line.text
        if content.startswith(prefix):
            content = content[len(prefix) :]
            if content.startswith(("* ", "**")) or content == "*":
                content = content[1:]
        result.append(_DocLine(content, line.source_lines))
    return result


def _literal_fragment(node: Node) -> _Fragment | None:
    if node.type == "raw_string_literal":
        content = node.named_child(0)
        text = content.text.decode() if content is not None and content.text is not None else ""
        return _Fragment(comment=False, lines=_numbered_lines(text, node.start_point.row + 1))

    if node.type == "string_literal":
        try:
            return _Fragment(comment=False, lines=_cooked_lines(node))
        except (KeyError, ValueError):
            return None
    return None


def _decode_escape(escape: str) -> str:
    if escape.startswith("\\u{"):
        return chr(int(escape[3:-1].replace("_", ""), 16))

    if escape.startswith("\\x"):
        return chr(int("0" + escape[1:], 0))
    return _ESCAPES[escape[1:]]


def _cooked_chunks(node: Node) -> Iterator[tuple[int, str, bool]]:
    continuation = False

    for part in node.named_children:
        text = (part.text or b"").decode()
        line = part.start_point.row + 1
        escape = part.type == "escape_sequence"
        if escape and text.startswith("\\\n"):
            continuation = True
            continue

        if continuation:
            trimmed = text.lstrip(" \t\r\n")
            line += text[: len(text) - len(trimmed)].count("\n")
            text = trimmed
            continuation = not text

        if escape:
            text = _decode_escape(text)
        yield line, text, not escape


def _cooked_lines(node: Node) -> list[_DocLine]:
    lines = []
    chars = []
    source_lines = []
    line = node.start_point.row + 1
    origin = None

    for start, text, physical in _cooked_chunks(node):
        line = start

        for char in text:
            if char == "\n":
                if chars and chars[-1] == "\r":
                    chars.pop()
                else:
                    source_lines.append(origin or line)
                lines.append(_DocLine("".join(chars), tuple(source_lines)))
                chars.clear()
                source_lines.clear()
                origin = None

                if physical:
                    line += 1
            elif char == "\r":
                source_lines.append(origin or line)
                chars.append(char)
                origin = None
            else:
                if origin is None and not char.isspace():
                    origin = line
                chars.append(char)

    if chars or not lines:
        source_lines.append(origin or line)
        lines.append(_DocLine("".join(chars), tuple(source_lines)))
    return lines


def _section_order(block: list[_Fragment]) -> list[tuple[int, str, str]]:
    mixed = any(doc.comment for doc in block) and any(not doc.comment for doc in block)
    lines = [(line, int(mixed and not doc.comment)) for doc in block for line in doc.lines]
    margin = min(
        (
            len(line.text) - len(line.text.lstrip(" \t")) + bias
            for line, bias in lines
            if line.text.strip()
        ),
        default=0,
    )
    markdown = []
    source_lines = []

    for line, bias in lines:
        text = line.text[max(0, margin - bias) :] if line.text.strip() else line.text
        markdown.append(text + "\n")
        if text.endswith("\r"):
            source_lines.extend(line.source_lines[:-1])
        else:
            source_lines.extend(line.source_lines)
    violations = []
    highest = -1
    tokens = _MARKDOWN.parse("".join(markdown))
    for index, token in enumerate(tokens):
        if token.type != "heading_open" or token.markup != "#" or token.map is None:
            continue
        section = tokens[index + 1].content
        if section not in _SECTIONS:
            continue
        rank = _SECTIONS.index(section)
        if rank < highest:
            violations.append((source_lines[token.map[0]], section, _SECTIONS[highest]))
        else:
            highest = rank
    return violations


def _check(source: bytes, parser: Parser) -> list[tuple[int, str, str]]:
    if sum(section in source for section in _SECTION_BYTES) <= 1 and not (
        b"doc" in source and any(escape in source for escape in (b"\\u{", b"\\x", b"\\\n"))
    ):
        return []

    violations = []

    for fragments in _doc_groups(parser.parse(source).root_node).values():
        block = []

        for _, fragment in sorted(fragments):
            if fragment is None:
                violations.extend(_section_order(block))
                block = []
            else:
                block.append(fragment)
        violations.extend(_section_order(block))
    return sorted(violations)


def _main() -> int:
    parser = Parser(RUST)

    for name in sys.stdin.buffer.read().split(b"\0"):
        if not name:
            continue
        path = Path(os.fsdecode(name))
        try:
            source = path.read_text(encoding="utf-8-sig").encode()
            path_text = path.as_posix()
            for number, section, previous in _check(source, parser):
                sys.stdout.write(f"section-order\t{number}\t{section} {previous}\t{path_text}\n")
        except (OSError, UnicodeError) as exc:
            sys.stderr.write(f"{path}: {exc}\n")
            return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(_main())
