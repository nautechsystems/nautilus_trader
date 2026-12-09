# nautilus-pyo3-stubgen

`nautilus-pyo3-stubgen` is NautilusTrader's Cargo workspace tool for generating Python type stubs.
It collects metadata from the Rust bindings in [`nautilus-pyo3`](../pyo3/README.md) and writes `.pyi`
files. The crate sets `publish = false`.

The workspace Cargo patch selects the unpublished [`pyo3-stub-gen` metadata crate](src/metadata/).
It provides the binding inventory and re-exports the procedural macros from
[`pyo3-stub-gen-derive`](src/derive/). The renderer in [`src/generate/`](src/generate/) reads the
inventory from the linked bindings. All three crates are workspace members.

The [attribution notice](NOTICE) records the revision of Jij Inc.'s `pyo3-stub-gen` and the local
adaptations. The imported code is available under the [MIT](LICENSE-MIT) or
[Apache 2.0](LICENSE-APACHE) license.

Run `make py-stubs` to generate stubs and wrapper docstrings for the wheel features. See the
[Python stub generation specification](../../docs/developer_guide/spec_python_stubs.md) for output
and Cargo packaging requirements.
