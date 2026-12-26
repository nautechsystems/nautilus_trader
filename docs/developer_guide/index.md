# Developer Guide

Guidance on developing and extending NautilusTrader, or contributing back to the project.

NautilusTrader has a **Rust core with Python bindings**:

- **Rust** handles networking, data parsing, order matching, and other performance-critical operations.
- **Python** provides the user-facing API for strategy development, configuration, and system integration.
- **PyO3** bridges the two, exposing Rust functionality to Python with minimal overhead.

This approach combines Python's simplicity and ecosystem with Rust's performance and memory safety.

## Contents

- [Environment Setup](environment_setup.md)
- [Design Principles](design_principles.md)
- [Callback Dispatch Contract](callback_dispatch.md)
- [Runtime Conformance Contract](runtime_conformance.md)
- [Coding Standards](coding_standards.md)
- [Shell Scripts](shell.md)
- [Rust](rust.md)
- [Python](python.md)
- [Python Stub Generation](spec_python_stubs.md)
- [Testing](testing.md)
- [Test Datasets](test_datasets.md)
- [Docs Style](docs.md)
- [Markdown Style](markdown_style.md)
- [Releases](releases.md)
- [Security Architecture](security.md)
- [Adapters](adapters.md)
- [Python Adapter Interface](python_adapters.md)
- [Data Testing Spec](spec_data_testing.md)
- [Execution Testing Spec](spec_exec_testing.md)
- [Benchmarking](benchmarking.md)
- [FFI Memory Contract](ffi.md)
- [Plugins](plugins.md)
