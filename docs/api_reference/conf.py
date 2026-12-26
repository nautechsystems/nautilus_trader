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

# Configuration file for the Sphinx documentation builder.
#
# This file only contains a selection of the most common options. For a full
# list see the documentation:
# https://www.sphinx-doc.org/en/master/usage/configuration.html

# -- Path setup --------------------------------------------------------------

# If extensions (or modules to document with autodoc) are in another directory,
# add these directories to sys.path here. If the directory is relative to the
# documentation root, use os.path.abspath to make it absolute, like shown here.
#

from __future__ import annotations

from importlib.util import find_spec
from typing import TYPE_CHECKING

from sphinx.addnodes import pending_xref
from sphinx.util.docstrings import prepare_docstring

import nautilus_trader


if TYPE_CHECKING:
    from docutils.nodes import document
    from sphinx.application import Sphinx


# -- Project information -----------------------------------------------------
project = "NautilusTrader"
author = "Nautech Systems Pty Ltd."
copyright = "2015-2026 Nautech Systems Pty Ltd"
version = nautilus_trader.__version__

# -- General configuration ---------------------------------------------------
extensions = [
    "myst_parser",
    "sphinx.ext.autodoc",
    "sphinx.ext.intersphinx",
    "sphinx.ext.napoleon",
    "sphinx_comments",
]

html_theme = "furo"
html_title = "NautilusTrader Python API"
html_favicon = "https://nautilustrader.io/docs/img/shell.ico"

html_theme_options = {
    "dark_css_variables": {
        "color-brand-primary": "#33bca4",
        "color-brand-content": "#33bca4",
        "color-background-primary": "#0d1117",
        "color-background-secondary": "#0e1316",
        "color-background-border": "#23282c",
        "color-foreground-primary": "#b7b7b7",
        "color-foreground-secondary": "#cdcdcd",
        "color-highlight-on-target": "#171c20",
        "color-api-name": "#33bca4",
        "color-api-pre-name": "#33bca4",
    },
    "light_css_variables": {
        "color-brand-primary": "#007e68",
        "color-brand-content": "#007e68",
    },
    "footer_icons": [],
    "source_repository": "https://github.com/nautechsystems/nautilus_trader",
    "source_branch": "develop",
    "source_directory": "docs/api_reference/",
}

html_show_sphinx = False
html_static_path = ["_static"]
html_css_files = ["custom.css"]

comments_config = {"hypothesis": False, "utterances": False}
exclude_patterns = ["**.ipynb_checkpoints", ".DS_Store", "Thumbs.db", "_build"]
source_suffix = [".rst", ".md"]

myst_enable_extensions = [
    "colon_fence",
    "dollarmath",
    "fieldlist",
    "linkify",
    "substitution",
    "tasklist",
]

myst_url_schemes = ("mailto", "http", "https")
suppress_warnings = ["myst.domains"]

add_module_names = False
todo_include_todos = False

autosummary_generate = True
autodoc_member_order = "bysource"
autoclass_content = "class"
autodoc_mock_imports = ["pandas", "pyarrow"]
if all(find_spec(module) is not None for module in autodoc_mock_imports):
    autodoc_mock_imports = []

# -- Extension configuration -------------------------------------------------
autodoc_default_options = {
    "undoc-members": True,
    "exclude-members": "__init__,__new__",
    "show-inheritance": True,
}

# -- Napoleon settings -------------------------------------------------------
napoleon_google_docstring = False
napoleon_numpy_docstring = True
napoleon_include_init_with_doc = False
napoleon_include_private_with_doc = False
napoleon_include_special_with_doc = False
napoleon_use_admonition_for_examples = True
napoleon_use_admonition_for_notes = True
napoleon_use_admonition_for_references = True
napoleon_use_ivar = False
napoleon_use_param = True
napoleon_use_rtype = True


def _process_api_docstring(
    _app: Sphinx,
    what: str,
    name: str,
    obj: object,
    _options: object,
    lines: list[str],
) -> None:
    if (
        what == "data"
        and type(obj) in {bool, float, int, str}
        and lines == prepare_docstring(type(obj).__doc__ or "")
    ):
        lines.clear()

    if name == "nautilus_trader.model.custom.customdataclass":
        lines[:] = (
            "\n".join(lines)
            .replace(
                "Register the decorated class with ``register_custom_data_class`` "
                "before wrapping instances in\n"
                "``CustomData``. Arrow is imported only when catalog encode "
                "or decode methods are used.",
                "For in-process routing, wrap instances in ``CustomData`` directly.\n"
                "For JSON reconstruction or catalog persistence, register the class with\n"
                "``register_custom_data_class``. Arrow-enabled builds require PyArrow to\n"
                "register the generated schema.",
            )
            .split("\n")
        )


def _render_none_as_text(_app: Sphinx, doctree: document) -> None:
    for reference in list(doctree.findall(pending_xref)):
        if reference.get("refdomain") == "py" and reference["reftarget"] == "None":
            reference.replace_self(reference.children)


def setup(app: Sphinx) -> None:
    """
    Register the Python API reference's Sphinx callbacks.
    """
    app.connect("autodoc-process-docstring", _process_api_docstring, priority=400)
    app.connect("doctree-read", _render_none_as_text)
