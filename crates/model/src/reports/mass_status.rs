// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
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

use std::fmt::{Debug, Display};

use indexmap::IndexMap;
use nautilus_core::{UUID4, UnixNanos};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};

use crate::{
    data::InstrumentClose,
    identifiers::{AccountId, ClientId, InstrumentId, Venue, VenueOrderId},
    reports::{fill::FillReport, order::OrderStatusReport, position::PositionStatusReport},
};

/// Venue evidence for the delivery of a dated option in one account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OptionDelivery {
    /// Contract expiration and payout per unit, in settlement currency.
    pub close: InstrumentClose,
    /// Signed position quantity that the venue delivered.
    pub signed_qty: Decimal,
}

/// Represents an execution mass status report for an execution client - including
/// status of all orders, trades for those orders and open positions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct ExecutionMassStatus {
    /// The client ID for the report.
    pub client_id: ClientId,
    /// The account ID for the report.
    pub account_id: AccountId,
    /// The venue for the report.
    pub venue: Venue,
    /// The report ID.
    pub report_id: UUID4,
    /// Local UNIX timestamp (nanoseconds) captured before report collection starts.
    pub ts_init: UnixNanos,
    /// Lower timestamp bound applied to historical reports, when bounded.
    #[serde(default)]
    lookback_start: Option<UnixNanos>,
    /// Whether every report source required for this mass status completed.
    #[serde(
        default = "default_true",
        deserialize_with = "deserialize_null_as_default"
    )]
    reports_complete: bool,
    /// The order status reports.
    order_reports: IndexMap<VenueOrderId, OrderStatusReport>,
    /// The fill reports.
    fill_reports: IndexMap<VenueOrderId, Vec<FillReport>>,
    /// The position status reports.
    position_reports: IndexMap<InstrumentId, Vec<PositionStatusReport>>,
    /// Authoritative option deliveries for this account.
    #[serde(
        default,
        deserialize_with = "deserialize_null_as_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    option_deliveries: Vec<OptionDelivery>,
    #[serde(
        default,
        deserialize_with = "deserialize_null_as_default",
        skip_serializing_if = "Vec::is_empty"
    )]
    position_settlements: Vec<FillReport>,
}

impl ExecutionMassStatus {
    /// Creates a new execution mass status report.
    #[must_use]
    pub fn new(
        client_id: ClientId,
        account_id: AccountId,
        venue: Venue,
        ts_init: UnixNanos,
        report_id: Option<UUID4>,
    ) -> Self {
        Self {
            client_id,
            account_id,
            venue,
            report_id: report_id.unwrap_or_default(),
            ts_init,
            lookback_start: None,
            reports_complete: true,
            order_reports: IndexMap::new(),
            fill_reports: IndexMap::new(),
            position_reports: IndexMap::new(),
            option_deliveries: Vec::new(),
            position_settlements: Vec::new(),
        }
    }

    /// Get a copy of the order reports map.
    #[must_use]
    pub fn order_reports(&self) -> IndexMap<VenueOrderId, OrderStatusReport> {
        self.order_reports.clone()
    }

    /// Returns a copy of the order fills grouped by venue order ID.
    ///
    /// Use [`Self::position_settlements`] for account settlements.
    #[must_use]
    pub fn fill_reports(&self) -> IndexMap<VenueOrderId, Vec<FillReport>> {
        self.fill_reports.clone()
    }

    /// Get a copy of the position reports map.
    #[must_use]
    pub fn position_reports(&self) -> IndexMap<InstrumentId, Vec<PositionStatusReport>> {
        self.position_reports.clone()
    }

    /// Returns the confirmed option deliveries for this account.
    #[must_use]
    pub fn option_deliveries(&self) -> &[OptionDelivery] {
        &self.option_deliveries
    }

    /// Attaches confirmed option delivery evidence.
    pub fn set_option_deliveries(&mut self, deliveries: Vec<OptionDelivery>) {
        self.option_deliveries = deliveries;
    }

    /// Returns account position settlements reported alongside order fills.
    #[must_use]
    pub fn position_settlements(&self) -> &[FillReport] {
        &self.position_settlements
    }

    /// Returns the lower timestamp bound applied to historical reports.
    #[must_use]
    pub const fn lookback_start(&self) -> Option<UnixNanos> {
        self.lookback_start
    }

    /// Returns whether every report source required for this mass status completed.
    #[must_use]
    pub const fn reports_complete(&self) -> bool {
        self.reports_complete
    }

    /// Sets the bounded historical report contract.
    pub const fn set_report_window(
        &mut self,
        lookback_start: Option<UnixNanos>,
        reports_complete: bool,
    ) {
        self.lookback_start = lookback_start;
        self.reports_complete = reports_complete;
    }

    /// Add order reports to the mass status.
    pub fn add_order_reports(&mut self, reports: Vec<OrderStatusReport>) {
        for report in reports {
            self.order_reports.insert(report.venue_order_id, report);
        }
    }

    /// Adds fill reports, keeping position settlements separate from order fills.
    pub fn add_fill_reports(&mut self, reports: Vec<FillReport>) {
        for report in reports {
            if report.is_settlement {
                self.position_settlements.push(report);
                continue;
            }

            self.fill_reports
                .entry(report.venue_order_id)
                .or_default()
                .push(report);
        }
    }

    /// Add position reports to the mass status.
    pub fn add_position_reports(&mut self, reports: Vec<PositionStatusReport>) {
        for report in reports {
            self.position_reports
                .entry(report.instrument_id)
                .or_default()
                .push(report);
        }
    }
}

const fn default_true() -> bool {
    true
}

// Arrow decoding yields null for empty lists and for rows from files written before the field
// existed. Null completeness is false because such a row holds no evidence of it.
fn deserialize_null_as_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Option::unwrap_or_default)
}

impl Display for ExecutionMassStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ExecutionMassStatus(client_id={}, account_id={}, venue={}, order_reports={}, fill_reports={}, position_reports={}, report_id={}, ts_init={})",
            self.client_id,
            self.account_id,
            self.venue,
            ReportMapDisplay(&self.order_reports),
            ReportListMapDisplay(&self.fill_reports),
            ReportListMapDisplay(&self.position_reports),
            self.report_id,
            self.ts_init,
        )
    }
}

struct ReportMapDisplay<'a, K, V>(&'a IndexMap<K, V>);

impl<K: Debug, V: Display> Display for ReportMapDisplay<'_, K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("{")?;

        for (index, (key, value)) in self.0.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }

            write!(f, "{key:?}: {value}")?;
        }

        f.write_str("}")
    }
}

struct ReportListMapDisplay<'a, K, V>(&'a IndexMap<K, Vec<V>>);

impl<K: Debug, V: Display> Display for ReportListMapDisplay<'_, K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("{")?;

        for (map_index, (key, values)) in self.0.iter().enumerate() {
            if map_index > 0 {
                f.write_str(", ")?;
            }

            write!(f, "{key:?}: [")?;

            for (value_index, value) in values.iter().enumerate() {
                if value_index > 0 {
                    f.write_str(", ")?;
                }

                write!(f, "{value}")?;
            }

            f.write_str("]")?;
        }

        f.write_str("}")
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use rstest::*;

    use super::*;
    use crate::{
        enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce},
        identifiers::{
            AccountId, ClientId, InstrumentId, PositionId, TradeId, Venue, VenueOrderId,
        },
        reports::{fill::FillReport, order::OrderStatusReport, position::PositionStatusReport},
        types::{Currency, Money, Price, Quantity},
    };

    fn test_execution_mass_status() -> ExecutionMassStatus {
        ExecutionMassStatus::new(
            ClientId::from("IB"),
            AccountId::from("IB-DU123456"),
            Venue::from("NASDAQ"),
            UnixNanos::from(1_000_000_000),
            None,
        )
    }

    fn create_test_order_report() -> OrderStatusReport {
        OrderStatusReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("AAPL.NASDAQ"),
            None,
            VenueOrderId::from("1"),
            OrderSide::Buy.into(),
            OrderType::Limit,
            TimeInForce::Gtc,
            OrderStatus::Accepted,
            Quantity::from("100"),
            Quantity::from("0"),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(3_000_000_000),
            None,
        )
    }

    fn create_test_fill_report() -> FillReport {
        FillReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("AAPL.NASDAQ"),
            VenueOrderId::from("1"),
            TradeId::from("T-001"),
            OrderSide::Buy,
            Quantity::from("50"),
            Price::from("150.00"),
            Money::new(1.0, Currency::USD()),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1_500_000_000),
            UnixNanos::from(2_500_000_000),
            None,
        )
    }

    fn create_test_position_report() -> PositionStatusReport {
        PositionStatusReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("AAPL.NASDAQ"),
            PositionSide::Long,
            Quantity::from("50"),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(3_000_000_000),
            None,                            // report_id
            Some(PositionId::from("P-001")), // venue_position_id
            None,                            // avg_px_open
        )
    }

    #[rstest]
    fn test_execution_mass_status_new() {
        let mass_status = test_execution_mass_status();

        assert_eq!(mass_status.client_id, ClientId::from("IB"));
        assert_eq!(mass_status.account_id, AccountId::from("IB-DU123456"));
        assert_eq!(mass_status.venue, Venue::from("NASDAQ"));
        assert_eq!(mass_status.ts_init, UnixNanos::from(1_000_000_000));
        assert_eq!(mass_status.lookback_start(), None);
        assert!(mass_status.reports_complete());
        assert!(mass_status.order_reports().is_empty());
        assert!(mass_status.fill_reports().is_empty());
        assert!(mass_status.position_reports().is_empty());
    }

    #[rstest]
    fn test_set_report_window() {
        let mut mass_status = test_execution_mass_status();
        let lookback_start = UnixNanos::from(500_000_000);

        mass_status.set_report_window(Some(lookback_start), false);

        assert_eq!(mass_status.lookback_start(), Some(lookback_start));
        assert!(!mass_status.reports_complete());
    }

    #[rstest]
    fn test_execution_mass_status_with_generated_report_id() {
        let mass_status = ExecutionMassStatus::new(
            ClientId::from("IB"),
            AccountId::from("IB-DU123456"),
            Venue::from("NASDAQ"),
            UnixNanos::from(1_000_000_000),
            None, // No report ID provided, should generate one
        );

        // Should have a generated UUID
        assert_ne!(
            mass_status.report_id.to_string(),
            "00000000-0000-0000-0000-000000000000"
        );
    }

    #[rstest]
    fn test_add_order_reports() {
        let mut mass_status = test_execution_mass_status();
        let order_report1 = create_test_order_report();

        let order_report2 = OrderStatusReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("MSFT.NASDAQ"),
            None,
            VenueOrderId::from("2"),
            OrderSide::Sell.into(),
            OrderType::Market,
            TimeInForce::Ioc,
            OrderStatus::Filled,
            Quantity::from("200"),
            Quantity::from("200"),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(3_000_000_000),
            None,
        );

        mass_status.add_order_reports(vec![order_report1.clone(), order_report2.clone()]);

        let order_reports = mass_status.order_reports();
        assert_eq!(order_reports.len(), 2);
        assert_eq!(
            order_reports.get(&VenueOrderId::from("1")),
            Some(&order_report1)
        );
        assert_eq!(
            order_reports.get(&VenueOrderId::from("2")),
            Some(&order_report2)
        );
    }

    #[rstest]
    fn test_add_fill_reports() {
        let mut mass_status = test_execution_mass_status();
        let fill_report1 = create_test_fill_report();

        let fill_report2 = FillReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("AAPL.NASDAQ"),
            VenueOrderId::from("1"), // Same venue order ID
            TradeId::from("T-002"),
            OrderSide::Buy,
            Quantity::from("50"),
            Price::from("151.00"),
            Money::new(1.5, Currency::USD()),
            LiquiditySide::Maker,
            None,
            None,
            UnixNanos::from(1_600_000_000),
            UnixNanos::from(2_600_000_000),
            None,
        );

        let mut settlement = fill_report1.clone();
        settlement.trade_id = TradeId::from("T-SETTLEMENT");
        settlement.is_settlement = true;
        mass_status.add_fill_reports(vec![
            fill_report1.clone(),
            settlement.clone(),
            fill_report2.clone(),
        ]);

        let fill_reports = mass_status.fill_reports();
        assert_eq!(fill_reports.len(), 1); // One entry because same venue order ID

        let fills_for_order = fill_reports.get(&VenueOrderId::from("1")).unwrap();
        assert_eq!(fills_for_order.len(), 2);
        assert_eq!(fills_for_order[0], fill_report1);
        assert_eq!(fills_for_order[1], fill_report2);
        assert_eq!(mass_status.position_settlements(), &[settlement]);
    }

    #[rstest]
    fn test_add_position_reports() {
        let mut mass_status = test_execution_mass_status();
        let position_report1 = create_test_position_report();

        let position_report2 = PositionStatusReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("AAPL.NASDAQ"), // Same instrument ID
            PositionSide::Short,
            Quantity::from("25"),
            UnixNanos::from(2_100_000_000),
            UnixNanos::from(3_100_000_000),
            None,
            None,
            None,
        );

        let position_report3 = PositionStatusReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("MSFT.NASDAQ"), // Different instrument
            PositionSide::Long,
            Quantity::from("100"),
            UnixNanos::from(2_200_000_000),
            UnixNanos::from(3_200_000_000),
            None,
            None,
            None,
        );

        mass_status.add_position_reports(vec![
            position_report1.clone(),
            position_report2.clone(),
            position_report3.clone(),
        ]);

        let position_reports = mass_status.position_reports();
        assert_eq!(position_reports.len(), 2); // Two instruments

        // Check AAPL positions
        let aapl_positions = position_reports
            .get(&InstrumentId::from("AAPL.NASDAQ"))
            .unwrap();
        assert_eq!(aapl_positions.len(), 2);
        assert_eq!(aapl_positions[0], position_report1);
        assert_eq!(aapl_positions[1], position_report2);

        // Check MSFT positions
        let msft_positions = position_reports
            .get(&InstrumentId::from("MSFT.NASDAQ"))
            .unwrap();
        assert_eq!(msft_positions.len(), 1);
        assert_eq!(msft_positions[0], position_report3);
    }

    #[rstest]
    fn test_add_multiple_fills_for_different_orders() {
        let mut mass_status = test_execution_mass_status();
        let fill_report1 = create_test_fill_report(); // venue_order_id = "1"

        let fill_report2 = FillReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("MSFT.NASDAQ"),
            VenueOrderId::from("2"), // Different venue order ID
            TradeId::from("T-003"),
            OrderSide::Sell,
            Quantity::from("75"),
            Price::from("300.00"),
            Money::new(2.0, Currency::USD()),
            LiquiditySide::Taker,
            None,
            None,
            UnixNanos::from(1_700_000_000),
            UnixNanos::from(2_700_000_000),
            None,
        );

        mass_status.add_fill_reports(vec![fill_report1.clone(), fill_report2.clone()]);

        let fill_reports = mass_status.fill_reports();
        assert_eq!(fill_reports.len(), 2); // Two different venue order IDs

        let fills_order_1 = fill_reports.get(&VenueOrderId::from("1")).unwrap();
        assert_eq!(fills_order_1.len(), 1);
        assert_eq!(fills_order_1[0], fill_report1);

        let fills_order_2 = fill_reports.get(&VenueOrderId::from("2")).unwrap();
        assert_eq!(fills_order_2.len(), 1);
        assert_eq!(fills_order_2[0], fill_report2);
    }

    #[rstest]
    fn test_comprehensive_mass_status() {
        let mut mass_status = test_execution_mass_status();

        // Add various reports
        let order_report = create_test_order_report();
        let fill_report = create_test_fill_report();
        let position_report = create_test_position_report();

        mass_status.add_order_reports(vec![order_report.clone()]);
        mass_status.add_fill_reports(vec![fill_report.clone()]);
        mass_status.add_position_reports(vec![position_report.clone()]);

        // Verify all reports are present
        assert_eq!(mass_status.order_reports().len(), 1);
        assert_eq!(mass_status.fill_reports().len(), 1);
        assert_eq!(mass_status.position_reports().len(), 1);

        // Verify specific content
        assert_eq!(
            mass_status.order_reports().get(&VenueOrderId::from("1")),
            Some(&order_report)
        );
        assert_eq!(
            mass_status
                .fill_reports()
                .get(&VenueOrderId::from("1"))
                .unwrap()[0],
            fill_report
        );
        assert_eq!(
            mass_status
                .position_reports()
                .get(&InstrumentId::from("AAPL.NASDAQ"))
                .unwrap()[0],
            position_report
        );
    }

    #[rstest]
    fn test_display() {
        let mass_status = test_execution_mass_status();

        assert_eq!(
            mass_status.to_string(),
            format!(
                "ExecutionMassStatus(client_id=IB, account_id=IB-DU123456, venue=NASDAQ, order_reports={{}}, fill_reports={{}}, position_reports={{}}, report_id={}, ts_init=1000000000)",
                mass_status.report_id,
            )
        );
    }

    #[rstest]
    fn test_display_with_reports_uses_report_display() {
        let mut mass_status = test_execution_mass_status();
        let order_report = create_test_order_report();
        let fill_report = create_test_fill_report();
        let position_report = create_test_position_report();
        let expected_order_report = order_report.to_string();
        let expected_fill_report = fill_report.to_string();
        let expected_position_report = position_report.to_string();

        mass_status.add_order_reports(vec![order_report]);
        mass_status.add_fill_reports(vec![fill_report]);
        mass_status.add_position_reports(vec![position_report]);

        assert_eq!(
            mass_status.to_string(),
            format!(
                "ExecutionMassStatus(client_id=IB, account_id=IB-DU123456, venue=NASDAQ, order_reports={{\"1\": {expected_order_report}}}, fill_reports={{\"1\": [{expected_fill_report}]}}, position_reports={{\"AAPL.NASDAQ\": [{expected_position_report}]}}, report_id={}, ts_init=1000000000)",
                mass_status.report_id,
            )
        );
    }

    #[rstest]
    fn test_report_map_display_uses_value_display() {
        let reports = IndexMap::from([("key", "value")]);

        assert_eq!(ReportMapDisplay(&reports).to_string(), "{\"key\": value}");
    }

    #[rstest]
    fn test_report_list_map_display_uses_value_display() {
        let reports = IndexMap::from([("key", vec!["one", "two"])]);

        assert_eq!(
            ReportListMapDisplay(&reports).to_string(),
            "{\"key\": [one, two]}"
        );
    }

    #[rstest]
    fn test_clone_and_equality() {
        let mass_status1 = test_execution_mass_status();
        let mass_status2 = mass_status1.clone();

        assert_eq!(mass_status1, mass_status2);
    }

    #[rstest]
    fn test_serialization_roundtrip() {
        let mut original = test_execution_mass_status();
        original.set_report_window(Some(UnixNanos::from(500_000_000)), false);

        // Test JSON serialization
        let json = serde_json::to_string(&original).unwrap();
        let deserialized: ExecutionMassStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(original, deserialized);
    }

    #[rstest]
    fn test_deserialization_defaults_unbounded_report_contract() {
        let original = test_execution_mass_status();
        let mut value = serde_json::to_value(original).unwrap();
        let object = value.as_object_mut().unwrap();
        object.remove("lookback_start");
        object.remove("reports_complete");

        let deserialized: ExecutionMassStatus = serde_json::from_value(value).unwrap();

        assert_eq!(deserialized.lookback_start(), None);
        assert!(deserialized.reports_complete());
    }

    #[rstest]
    fn test_deserialization_treats_null_as_absent_evidence() {
        let original = test_execution_mass_status();
        let mut value = serde_json::to_value(&original).unwrap();
        let object = value.as_object_mut().unwrap();
        for name in [
            "lookback_start",
            "reports_complete",
            "option_deliveries",
            "position_settlements",
        ] {
            object.insert(name.to_string(), serde_json::Value::Null);
        }

        let deserialized: ExecutionMassStatus = serde_json::from_value(value).unwrap();

        let mut expected = original;
        expected.set_report_window(None, false);
        assert_eq!(deserialized, expected);
    }

    #[rstest]
    fn test_empty_mass_status_accessors() {
        let mass_status = test_execution_mass_status();

        // All collections should be empty initially
        assert!(mass_status.order_reports().is_empty());
        assert!(mass_status.fill_reports().is_empty());
        assert!(mass_status.position_reports().is_empty());
    }

    #[rstest]
    fn test_add_empty_reports() {
        let mut mass_status = test_execution_mass_status();

        // Adding empty vectors should work without issues
        mass_status.add_order_reports(vec![]);
        mass_status.add_fill_reports(vec![]);
        mass_status.add_position_reports(vec![]);

        // Should still be empty
        assert!(mass_status.order_reports().is_empty());
        assert!(mass_status.fill_reports().is_empty());
        assert!(mass_status.position_reports().is_empty());
    }

    #[rstest]
    fn test_overwrite_order_reports() {
        let mut mass_status = test_execution_mass_status();
        let venue_order_id = VenueOrderId::from("1");

        // Add first order report
        let order_report1 = create_test_order_report();
        mass_status.add_order_reports(vec![order_report1.clone()]);

        // Add second order report with same venue order ID (should overwrite)
        let order_report2 = OrderStatusReport::new(
            AccountId::from("IB-DU123456"),
            InstrumentId::from("AAPL.NASDAQ"),
            None,
            venue_order_id,
            OrderSide::Sell.into(), // Different side
            OrderType::Market,
            TimeInForce::Ioc,
            OrderStatus::Filled,
            Quantity::from("200"),
            Quantity::from("200"),
            UnixNanos::from(1_000_000_000),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(3_000_000_000),
            None,
        );

        mass_status.add_order_reports(vec![order_report2.clone()]);

        // Should have only one report (the latest one)
        let order_reports = mass_status.order_reports();
        assert_eq!(order_reports.len(), 1);
        assert_eq!(order_reports.get(&venue_order_id), Some(&order_report2));
        assert_ne!(order_reports.get(&venue_order_id), Some(&order_report1));
    }
}
