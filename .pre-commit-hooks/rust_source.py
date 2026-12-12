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
# Standalone scripts import this module from their own directory.
# ruff: noqa: INP001
"""
Parse attributes and comments in Rust source.
"""

import re

import tree_sitter_rust
from tree_sitter import Language
from tree_sitter import Node
from tree_sitter import Query


COMMENT_NODES = {"block_comment", "line_comment"}
RUST = Language(tree_sitter_rust.language())
RUST_ATTRIBUTES = Query(RUST, "[(attribute_item) (inner_attribute_item)] @attribute")


def rustfmt_skip(nodes: list[Node]) -> bool:
    """
    Return whether the attribute marks a Rustfmt skip region.
    """
    tokens = [node for node in nodes if node.type not in COMMENT_NODES]
    if b"".join(re.sub(rb"\s+", b"", node.text or b"") for node in tokens) == b"rustfmt::skip":
        return True

    match tokens:
        case [name, arguments] if name.text == b"cfg_attr" and arguments.type == "token_tree":
            args = [arg for arg in arguments.children[1:-1] if arg.type not in COMMENT_NODES]
        case _:
            return False

    if args and args[-1].type == ",":
        args.pop()
    commas = [index for index, arg in enumerate(args) if arg.type == ","]
    return len(commas) == 1 and rustfmt_skip(args[commas[0] + 1 :])
