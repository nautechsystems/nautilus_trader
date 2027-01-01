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

use std::path::Path;

use nautilus_model::identifiers::InstrumentId;
use nautilus_pyo3::register_embedded_module;
use pyo3::{prelude::*, types::PyList};
use rstest::rstest;

#[rstest]
fn test_embedded_module_shares_host_types_and_selects_adapters() {
    register_embedded_module();
    Python::initialize();

    Python::attach(|py| {
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../python");
        let path = py.import("sys").unwrap().getattr("path").unwrap();
        path.cast::<PyList>()
            .unwrap()
            .insert(0, source.as_os_str())
            .unwrap();

        let module = py.import("_libnautilus").unwrap();
        let named = py.import("nautilus_trader._libnautilus").unwrap();
        let model = py.import("nautilus_trader.model").unwrap();
        let class = model.getattr("InstrumentId").unwrap();
        let value = class
            .call_method1("from_str", ("ETHUSDT.BINANCE",))
            .unwrap();
        let instrument_id = value.extract::<InstrumentId>().unwrap();

        assert!(module.is(&named));
        assert!(class.is(py.get_type::<InstrumentId>()));
        assert_eq!(instrument_id, InstrumentId::from("ETHUSDT.BINANCE"));

        let sys_modules = py.import("sys").unwrap().getattr("modules").unwrap();
        let module_dict = module.dict();

        let adapters = [
            "aperiodic",
            "architect_ax",
            "betfair",
            "binance",
            "bybit",
            "coinapi",
            "coinbase",
            "databento",
            "deribit",
            "derive",
            "dydx",
            "finfeed",
            "gridnews",
            "hyperliquid",
            "interactive_brokers",
            "kalshi",
            "kraken",
            "lighter",
            "okx",
            "polymarket",
            "sandbox",
            "tardis",
        ];

        for name in adapters {
            assert!(
                !module_dict.contains(name).unwrap(),
                "{name} should not be initialized eagerly"
            );
            assert!(
                !sys_modules
                    .contains(format!("nautilus_trader._libnautilus.{name}"))
                    .unwrap(),
                "{name} should not be in sys.modules eagerly"
            );
        }

        for (index, name) in adapters.iter().enumerate() {
            assert_eq!(
                module.hasattr(*name).unwrap(),
                cfg!(feature = "adapters"),
                "{name}"
            );

            if cfg!(feature = "adapters") {
                for remaining in &adapters[index + 1..] {
                    assert!(
                        !module_dict.contains(*remaining).unwrap(),
                        "loading {name} should not initialize {remaining}"
                    );
                }
            }
        }
    });
}
