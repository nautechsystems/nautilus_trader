// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! The evidence column of the order meaning and fill matcher tables: wire facts are read from the
//! pinned rust-ibapi package, probes not yet run from the Markdown file beside each table.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// Prefix of a row resting on an assumption; the probe after it must be a heading of the
/// table's Markdown file.
pub(super) const ASSUMED: &str = "ASSUMED: ";

/// Prefix of a row whose event the library itself produces, with the reason for its outcome; it
/// makes no claim about TWS.
pub(super) const LIBRARY: &str = "LIBRARY: ";

fn wire_facts(file: &str) -> &'static str {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(cargo)
            .args(["metadata", "--format-version", "1", "--locked", "--offline"])
            .arg("--manifest-path")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"))
            .output()
            .expect("run cargo metadata");
        assert!(
            output.status.success(),
            "cargo metadata failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("parse cargo metadata");
        let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
        let adapter_id = metadata["packages"]
            .as_array()
            .and_then(|packages| {
                packages.iter().find(|package| {
                    package["manifest_path"].as_str().map(Path::new) == Some(&adapter)
                })
            })
            .and_then(|package| package["id"].as_str())
            .expect("adapter package in cargo metadata");
        let ibapi_id = metadata["resolve"]["nodes"]
            .as_array()
            .and_then(|nodes| nodes.iter().find(|node| node["id"] == adapter_id))
            .and_then(|node| node["deps"].as_array())
            .and_then(|deps| deps.iter().find(|dep| dep["name"] == "ibapi"))
            .and_then(|dep| dep["pkg"].as_str())
            .expect("ibapi dependency of the adapter in cargo metadata");
        let manifest = metadata["packages"]
            .as_array()
            .and_then(|packages| packages.iter().find(|package| package["id"] == ibapi_id))
            .and_then(|package| package["manifest_path"].as_str())
            .expect("ibapi package in cargo metadata");
        PathBuf::from(manifest)
            .parent()
            .expect("ibapi manifest directory")
            .join("docs/wire-facts")
    });
    let path = dir.join(file);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    Box::leak(text.into_boxed_str())
}

/// The GitHub anchor of a Markdown heading.
pub(super) fn anchor(heading: &str) -> String {
    heading
        .to_lowercase()
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// The `### ` heading of `text` whose GitHub anchor is `wanted`.
fn heading(text: &'static str, wanted: &str) -> Option<&'static str> {
    text.lines()
        .filter_map(|line| line.strip_prefix("### "))
        .find(|heading| anchor(heading) == wanted)
}

/// Panics unless `evidence` is not empty and each item is a heading anchor in rust-ibapi's
/// `docs/wire-facts` (`file.md#anchor`), an [`ASSUMED`] probe that is a heading in `probes`, or a
/// [`LIBRARY`] reason.
pub(super) fn check(probes: &'static str, row: &str, evidence: &[&str]) {
    assert!(!evidence.is_empty(), "{row}: no evidence");
    for item in evidence {
        if let Some(probe) = item.strip_prefix(ASSUMED) {
            assert!(
                heading(probes, &anchor(probe)).is_some(),
                "{row}: the probe list has no heading for the probe \"{probe}\""
            );
        } else if item
            .strip_prefix(LIBRARY)
            .is_some_and(|reason| !reason.is_empty())
        {
        } else {
            let (file, wanted) = item
                .split_once('#')
                .unwrap_or_else(|| panic!("{row}: evidence {item:?} is not file.md#anchor"));
            assert!(
                heading(wire_facts(file), wanted).is_some(),
                "{row}: no heading in docs/wire-facts/{file} has the anchor #{wanted}"
            );
        }
    }
}

/// Panics unless `text` appears in the section under one of the wire-fact headings `evidence`
/// cites, with runs of whitespace (a line wrap) read as one space: the row claims TWS sent it.
pub(super) fn check_recorded(row: &str, text: &str, evidence: &[&str]) {
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let found = evidence
        .iter()
        .filter(|item| !item.starts_with(ASSUMED) && !item.starts_with(LIBRARY))
        .filter_map(|item| item.split_once('#'))
        .any(|(file, wanted)| {
            wire_facts(file)
                .split("\n### ")
                .find(|section| {
                    section
                        .lines()
                        .next()
                        .is_some_and(|heading| anchor(heading) == wanted)
                })
                .is_some_and(|section| words(section).contains(&words(text)))
        });
    assert!(found, "{row}: no cited wire fact records the text {text:?}");
}

/// One evidence cell for the Markdown mirror: a wire fact named by its file and heading, an
/// [`ASSUMED`] probe as a link to its heading in the same file.
pub(super) fn cell(evidence: &[&str]) -> String {
    evidence
        .iter()
        .map(|item| {
            if let Some(probe) = item.strip_prefix(ASSUMED) {
                format!("{ASSUMED}[{probe}](#{})", anchor(probe))
            } else if item.starts_with(LIBRARY) {
                (*item).to_string()
            } else {
                let (file, wanted) = item
                    .split_once('#')
                    .unwrap_or_else(|| panic!("evidence {item:?} is not file.md#anchor"));
                let title = heading(wire_facts(file), wanted).unwrap_or_else(|| {
                    panic!("no heading in docs/wire-facts/{file} has the anchor #{wanted}")
                });
                format!("{file}: {title}")
            }
        })
        .collect::<Vec<_>>()
        .join("<br>")
}

/// Panics unless `mirror` holds `table`, ignoring the padding of its cells, and prints the table
/// to paste there; pad the pasted table with `scripts/check-markdown-tables.py`.
pub(super) fn assert_mirrored(mirror: &str, machine: &str, table: &str) {
    assert!(
        unpadded(mirror).contains(&unpadded(table)),
        "the Markdown file does not mirror the {machine} table; replace it with:\n\n{table}"
    );
}

fn unpadded(text: &str) -> String {
    text.lines()
        .map(|line| {
            if !line.starts_with('|') {
                return line.to_string();
            }
            line.split('|')
                .map(|cell| {
                    let cell = cell.trim();
                    if !cell.is_empty() && cell.chars().all(|c| matches!(c, '-' | ':')) {
                        "---"
                    } else {
                        cell
                    }
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}
