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

//! Python bindings for `GridNews` custom data.

use nautilus_core::{UnixNanos, python::to_pyvalue_err};
use pyo3::prelude::*;

use crate::news::{GridNewsEvent, GridNewsKind, GridNewsSource, check_required_text};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl GridNewsEvent {
    /// A news item, such as an article or press release, carried as Nautilus custom data.
    #[new]
    #[expect(clippy::too_many_arguments)]
    #[pyo3(signature = (id, kind, title, symbols, ts_event, ts_init, description=None, source_url=None, source=None, published_at=None, published_at_basis=None, detected_at=None, cataloged_at=None, withheld=false))]
    fn py_new(
        id: String,
        kind: &str,
        title: String,
        symbols: Vec<String>,
        ts_event: u64,
        ts_init: u64,
        description: Option<String>,
        source_url: Option<String>,
        source: Option<GridNewsSource>,
        published_at: Option<u64>,
        published_at_basis: Option<String>,
        detected_at: Option<u64>,
        cataloged_at: Option<u64>,
        withheld: bool,
    ) -> PyResult<Self> {
        check_required_text(&id, &title).map_err(to_pyvalue_err)?;
        let kind = kind
            .parse::<GridNewsKind>()
            .map_err(|_| to_pyvalue_err(format!("Invalid GridNews item kind, was '{kind}'")))?;

        Ok(Self {
            id,
            kind,
            title,
            description,
            source_url,
            source,
            symbols,
            published_at: published_at.map(UnixNanos::from),
            published_at_basis,
            detected_at: detected_at.map(UnixNanos::from),
            cataloged_at: cataloged_at.map(UnixNanos::from),
            ts_event: ts_event.into(),
            ts_init: ts_init.into(),
            withheld,
        })
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }

    /// The provider's item identifier.
    #[getter]
    fn id(&self) -> &str {
        &self.id
    }

    /// Whether the item is an article, a press release, or another provider kind.
    #[getter]
    const fn kind(&self) -> &'static str {
        self.kind.as_str()
    }

    /// The item headline.
    #[getter]
    fn title(&self) -> &str {
        &self.title
    }

    /// The article excerpt or press release text, when supplied.
    #[getter]
    fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    /// The original item's URL, when supplied.
    #[getter]
    fn source_url(&self) -> Option<&str> {
        self.source_url.as_deref()
    }

    /// The provider's original source metadata, when supplied.
    #[getter]
    fn source(&self) -> Option<GridNewsSource> {
        self.source.clone()
    }

    /// Provider symbol tags, in the order supplied.
    #[getter]
    fn symbols(&self) -> Vec<String> {
        self.symbols.clone()
    }

    /// The provider's ordering time, which can be an estimate.
    #[getter]
    fn published_at(&self) -> Option<u64> {
        self.published_at.map(|time| time.as_u64())
    }

    /// The provider's basis for the ordering time. Only `publisher` identifies publisher time.
    #[getter]
    fn published_at_basis(&self) -> Option<&str> {
        self.published_at_basis.as_deref()
    }

    /// When the provider queued the item for ingestion, when supplied.
    #[getter]
    fn detected_at(&self) -> Option<u64> {
        self.detected_at.map(|time| time.as_u64())
    }

    /// When the provider created the catalog row, when supplied.
    #[getter]
    fn cataloged_at(&self) -> Option<u64> {
        self.cataloged_at.map(|time| time.as_u64())
    }

    /// The trusted publisher time, or the detection, catalog, or observation time in that order.
    #[getter]
    fn ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    /// Local observation time for the live item or historical response.
    #[getter]
    fn ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }

    /// Whether the provider marks the item as withheld from its stream.
    #[getter]
    const fn withheld(&self) -> bool {
        self.withheld
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl GridNewsSource {
    /// The original source reported by the provider.
    #[new]
    #[pyo3(signature = (id=None, name=None))]
    const fn py_new(id: Option<String>, name: Option<String>) -> Self {
        Self { id, name }
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }

    /// The provider's source identifier, when supplied.
    #[getter]
    fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    /// The source display name, when supplied.
    #[getter]
    fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }
}
