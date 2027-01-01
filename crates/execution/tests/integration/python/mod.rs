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

mod config;
mod fee;
mod fill;
mod latency;

use nautilus_execution::{matching_engine::config::OrderPriorityResetPolicy, python::execution};
use pyo3::{prelude::*, types::PyModule};
use rstest::rstest;

#[rstest]
#[case("PRICE_CHANGE", OrderPriorityResetPolicy::PriceChange)]
#[case(
    "PRICE_OR_QUANTITY_INCREASE",
    OrderPriorityResetPolicy::PriceOrQuantityIncrease
)]
#[case("ANY_MODIFY", OrderPriorityResetPolicy::AnyModify)]
fn test_order_priority_reset_policy_python_export(
    #[case] name: &str,
    #[case] expected: OrderPriorityResetPolicy,
) {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "execution").unwrap();
        execution(py, &module).unwrap();
        let policy = module.getattr("OrderPriorityResetPolicy").unwrap();
        let member = policy.getattr(name).unwrap();
        assert_eq!(
            policy
                .getattr("__module__")
                .unwrap()
                .extract::<String>()
                .unwrap(),
            "nautilus_trader.execution"
        );
        assert_eq!(
            member.extract::<OrderPriorityResetPolicy>().unwrap(),
            expected
        );
        assert!(member.eq(expected as isize).unwrap());
        assert_eq!(member.hash().unwrap(), expected as isize);
    });
}
