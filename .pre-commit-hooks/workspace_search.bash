#!/usr/bin/env bash

rg_workspace() {
  command rg "$@" --glob '!crates/pyo3-stubgen/src/{derive,generate,metadata}/**' \
    --glob '!crates/pyo3-stubgen/src/{generate,pyproject,rule_name}.rs' \
    --glob '!crates/pyo3-stubgen/tests/**'
}
