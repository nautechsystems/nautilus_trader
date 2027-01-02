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

use std::{
    collections::HashMap,
    error::Error,
    hash::{Hash, Hasher},
};

use nautilus_core::{UnixNanos, correctness::CorrectnessError};
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;

#[cfg(feature = "defi")]
use crate::types::fixed::MAX_FLOAT_PRECISION;
use crate::{
    expressions::{Bindings, CompiledExpression, ExpressionError, QuotePlan, compile_numeric},
    identifiers::{InstrumentId, Symbol, Venue},
    types::{Price, fixed::check_fixed_precision},
};

const MAX_INLINE_COMPONENTS: usize = 8;
const MAX_VARYING_INPUTS: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum SyntheticInstrumentError {
    #[error("{0}")]
    Validation(#[from] CorrectnessError),
    #[error("{source}")]
    Expression {
        #[source]
        source: Box<dyn Error + Send + Sync + 'static>,
    },
    #[error("Missing price for component: {component_name}")]
    MissingInput { component_name: String },
    #[error("Expected {expected} input values, received {actual}")]
    InputCountMismatch { expected: usize, actual: usize },
    #[error("Non-finite input price for component {component_name}: {value}")]
    NonFiniteInput { component_name: String, value: f64 },
    #[error("Formula result produced invalid price: {source}")]
    InvalidPriceResult {
        #[source]
        source: CorrectnessError,
    },
}

impl SyntheticInstrumentError {
    fn expression(source: ExpressionError) -> Self {
        Self::Expression {
            source: Box::new(source),
        }
    }
}

/// Represents a synthetic instrument with prices derived from component instruments using a
/// formula.
///
/// The `id` for the synthetic will become `{symbol}.{SYNTH}`.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct SyntheticInstrument {
    /// The unique identifier for the synthetic instrument.
    pub id: InstrumentId,
    /// The price precision for the synthetic instrument.
    pub price_precision: u8,
    /// The minimum price increment.
    pub price_increment: Price,
    /// The component instruments for the synthetic instrument.
    pub components: Vec<InstrumentId>,
    /// The derivation formula for the synthetic instrument.
    pub formula: String,
    /// UNIX timestamp (nanoseconds) when the data event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the data object was initialized.
    pub ts_init: UnixNanos,
    component_names: Vec<String>,
    compiled_formula: CompiledExpression,
}

impl Serialize for SyntheticInstrument {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("SyntheticInstrument", 7)?;
        state.serialize_field("id", &self.id)?;
        state.serialize_field("price_precision", &self.price_precision)?;
        state.serialize_field("price_increment", &self.price_increment)?;
        state.serialize_field("components", &self.components)?;
        state.serialize_field("formula", &self.formula)?;
        state.serialize_field("ts_event", &self.ts_event)?;
        state.serialize_field("ts_init", &self.ts_init)?;
        state.end()
    }
}

impl<'de> Deserialize<'de> for SyntheticInstrument {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            id: InstrumentId,
            price_precision: u8,
            price_increment: Price,
            components: Vec<InstrumentId>,
            formula: String,
            ts_event: UnixNanos,
            ts_init: UnixNanos,
        }

        let fields = Fields::deserialize(deserializer)?;
        let component_names = component_names_from_components(&fields.components);
        let compiled_formula =
            compile_formula(&fields.formula, &component_names).map_err(serde::de::Error::custom)?;

        Ok(Self {
            id: fields.id,
            price_precision: fields.price_precision,
            price_increment: fields.price_increment,
            components: fields.components,
            formula: fields.formula,
            ts_event: fields.ts_event,
            ts_init: fields.ts_init,
            component_names,
            compiled_formula,
        })
    }
}

#[bon::bon]
impl SyntheticInstrument {
    fn new_checked(
        symbol: Symbol,
        price_precision: u8,
        components: Vec<InstrumentId>,
        formula: &str,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Result<Self, SyntheticInstrumentError> {
        #[cfg(feature = "defi")]
        if price_precision > MAX_FLOAT_PRECISION {
            return Err(CorrectnessError::PredicateViolation {
                message: format!(
                    "`precision` exceeded maximum float precision ({MAX_FLOAT_PRECISION}), use `Price::from_wei()` for wei values instead"
                ),
            }
            .into());
        }

        check_fixed_precision(price_precision)?;

        let price_increment = Price::from_mantissa_exponent_checked(
            1,
            -price_precision.cast_signed(),
            price_precision,
        )?;
        let component_names = component_names_from_components(&components);
        let compiled_formula = compile_formula(formula, &component_names)?;

        Ok(Self {
            id: InstrumentId::new(symbol, Venue::synthetic()),
            price_precision,
            price_increment,
            components,
            formula: formula.to_string(),
            component_names,
            compiled_formula,
            ts_event,
            ts_init,
        })
    }

    /// Returns a fluent builder for a [`SyntheticInstrument`] instance.
    ///
    /// The builder derives the instrument ID and price increment, compiles the formula against the
    /// component identifiers, and stores the compiled expression on `build`.
    ///
    /// # Errors
    ///
    /// Returns an error if input validation or formula compilation fails.
    #[builder(start_fn = builder, finish_fn = build)]
    pub fn build_checked(
        symbol: Symbol,
        price_precision: u8,
        components: Vec<InstrumentId>,
        formula: &str,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Result<Self, SyntheticInstrumentError> {
        Self::new_checked(
            symbol,
            price_precision,
            components,
            formula,
            ts_event,
            ts_init,
        )
    }

    /// Returns whether the given formula compiles against the provided components.
    #[must_use]
    pub fn is_valid_formula_for_components(formula: &str, components: &[InstrumentId]) -> bool {
        let component_names = component_names_from_components(components);
        compile_formula(formula, &component_names).is_ok()
    }

    /// Returns whether the given formula compiles against this instrument's components.
    #[must_use]
    pub fn is_valid_formula(&self, formula: &str) -> bool {
        Self::is_valid_formula_for_components(formula, &self.components)
    }

    /// Replaces the derivation formula, recompiling it against the existing components.
    ///
    /// # Errors
    ///
    /// Returns an error if parsing the new formula fails.
    pub fn change_formula(&mut self, formula: &str) -> Result<(), SyntheticInstrumentError> {
        let compiled_formula = compile_formula(formula, &self.component_names)?;
        self.formula = formula.to_string();
        self.compiled_formula = compiled_formula;
        Ok(())
    }

    /// Calculates the price of the synthetic instrument based on component input prices provided as a map.
    ///
    /// # Errors
    ///
    /// Returns an error if formula evaluation fails or a required component price is missing from
    /// the input map.
    pub fn calculate_from_map(
        &self,
        inputs: &HashMap<String, f64>,
    ) -> Result<Price, SyntheticInstrumentError> {
        let n = self.component_names.len();
        let mut buf = [0.0_f64; MAX_INLINE_COMPONENTS];

        let resolve_input = |component_name: &String| {
            inputs.get(component_name).copied().ok_or_else(|| {
                SyntheticInstrumentError::MissingInput {
                    component_name: component_name.clone(),
                }
            })
        };

        let input_values: &[f64] = if n <= MAX_INLINE_COMPONENTS {
            for (i, component_name) in self.component_names.iter().enumerate() {
                buf[i] = resolve_input(component_name)?;
            }

            &buf[..n]
        } else {
            // Fallback for large component sets
            let input_values = self
                .component_names
                .iter()
                .map(resolve_input)
                .collect::<Result<Vec<_>, _>>()?;
            return self.calculate(&input_values);
        };

        self.calculate(input_values)
    }

    /// Returns the lowest and highest formula prices over component bid and ask choices.
    ///
    /// Supply one `(bid, ask)` pair per component in definition order. Repeated references use
    /// the same side. If the formula's direction for each component is known, two evaluations
    /// suffice. Otherwise, the calculation checks every combination of quoted sides.
    ///
    /// # Errors
    ///
    /// Returns an error if the input count is wrong, any input is non-finite, formula evaluation
    /// fails, or exhaustive evaluation requires more than eight referenced inputs with distinct
    /// bids and asks.
    pub fn calculate_quote(
        &self,
        inputs: &[(f64, f64)],
    ) -> Result<(Price, Price), SyntheticInstrumentError> {
        self.check_input_count(inputs.len())?;
        let mut buf = [0.0; MAX_INLINE_COMPONENTS];
        let mut overflow;

        let prices = if let Some(slice) = buf.get_mut(..inputs.len()) {
            slice
        } else {
            overflow = vec![0.0; inputs.len()];
            &mut overflow
        };

        for ((name, &(bid, ask)), price) in self
            .component_names
            .iter()
            .zip(inputs)
            .zip(prices.iter_mut())
        {
            check_input(name, bid)?;
            check_input(name, ask)?;
            *price = bid.min(ask);
        }

        match &self.compiled_formula.quote_plan {
            QuotePlan::Monotone(decreasing) => {
                for &slot in decreasing {
                    let (bid, ask) = inputs[slot];
                    prices[slot] = bid.max(ask);
                }

                let low = self.evaluate_price(prices)?;

                for (price, &sides) in prices.iter_mut().zip(inputs) {
                    *price = opposite_side(*price, sides);
                }

                Ok((low, self.evaluate_price(prices)?))
            }
            QuotePlan::Combinations(slots) => self.evaluate_combinations(inputs, slots, prices),
        }
    }

    fn evaluate_combinations(
        &self,
        inputs: &[(f64, f64)],
        slots: &[usize],
        prices: &mut [f64],
    ) -> Result<(Price, Price), SyntheticInstrumentError> {
        let varying: SmallVec<[usize; MAX_VARYING_INPUTS]> = slots
            .iter()
            .copied()
            .filter(|&slot| inputs[slot].0.to_bits() != inputs[slot].1.to_bits())
            .take(MAX_VARYING_INPUTS + 1)
            .collect();

        if varying.len() > MAX_VARYING_INPUTS {
            return Err(SyntheticInstrumentError::expression(
                ExpressionError::QuoteInputLimit {
                    max: MAX_VARYING_INPUTS,
                },
            ));
        }

        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;

        // Gray code visits each combination once with a single side change per step
        for step in 0..(1_usize << varying.len()) {
            if step != 0 {
                let slot = varying[step.trailing_zeros() as usize];
                prices[slot] = opposite_side(prices[slot], inputs[slot]);
            }

            let value = self.evaluate_number(prices)?;
            if !value.is_finite() {
                // min and max ignore NaN. Preserve it for the checked price conversion.
                low = value;
                break;
            }

            low = low.min(value);
            high = high.max(value);
        }

        // Rounding to a fixed precision preserves order, so only the extrema need conversion.
        Ok((self.make_price(low)?, self.make_price(high)?))
    }

    /// Calculates the price of the synthetic instrument based on the given component input prices
    /// provided as an array of `f64` values.
    ///
    /// # Errors
    ///
    /// Returns an error if the input length does not match, any input is non-finite, or formula
    /// evaluation fails.
    pub fn calculate(&self, inputs: &[f64]) -> Result<Price, SyntheticInstrumentError> {
        self.check_input_count(inputs.len())?;

        for (name, &value) in self.component_names.iter().zip(inputs) {
            check_input(name, value)?;
        }

        self.evaluate_price(inputs)
    }

    fn check_input_count(&self, count: usize) -> Result<(), SyntheticInstrumentError> {
        if count != self.component_names.len() {
            return Err(SyntheticInstrumentError::InputCountMismatch {
                expected: self.component_names.len(),
                actual: count,
            });
        }

        Ok(())
    }

    fn evaluate_price(&self, inputs: &[f64]) -> Result<Price, SyntheticInstrumentError> {
        self.make_price(self.evaluate_number(inputs)?)
    }

    fn evaluate_number(&self, inputs: &[f64]) -> Result<f64, SyntheticInstrumentError> {
        self.compiled_formula
            .eval_number(inputs)
            .map_err(SyntheticInstrumentError::expression)
    }

    fn make_price(&self, value: f64) -> Result<Price, SyntheticInstrumentError> {
        Price::new_checked(value, self.price_precision)
            .map_err(|source| SyntheticInstrumentError::InvalidPriceResult { source })
    }
}

// A formula can distinguish signed zeros through division.
fn opposite_side(price: f64, (bid, ask): (f64, f64)) -> f64 {
    if price.to_bits() == bid.to_bits() {
        ask
    } else {
        bid
    }
}

fn check_input(name: &str, value: f64) -> Result<(), SyntheticInstrumentError> {
    if !value.is_finite() {
        return Err(SyntheticInstrumentError::NonFiniteInput {
            component_name: name.to_string(),
            value,
        });
    }

    Ok(())
}

fn component_names_from_components(components: &[InstrumentId]) -> Vec<String> {
    components.iter().map(ToString::to_string).collect()
}

/// # Errors
///
/// Returns an error if primary component names collide.
fn build_bindings(component_names: &[String]) -> Result<Bindings, SyntheticInstrumentError> {
    let mut bindings = Bindings::new();
    for (slot, component_name) in component_names.iter().enumerate() {
        bindings
            .add(slot, component_name)
            .map_err(SyntheticInstrumentError::expression)?;
    }

    for (slot, component_name) in component_names.iter().enumerate() {
        let legacy_name = component_name.replace('-', "_");
        if legacy_name != *component_name {
            bindings
                .add_alias(slot, &legacy_name)
                .map_err(SyntheticInstrumentError::expression)?;
        }
    }

    Ok(bindings)
}

/// # Errors
///
/// Returns an error if parsing or semantic validation fails.
fn compile_formula(
    formula: &str,
    component_names: &[String],
) -> Result<CompiledExpression, SyntheticInstrumentError> {
    let bindings = build_bindings(component_names)?;
    compile_numeric(formula, &bindings).map_err(SyntheticInstrumentError::expression)
}

impl PartialEq<Self> for SyntheticInstrument {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Eq for SyntheticInstrument {}

impl Hash for SyntheticInstrument {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use rstest::rstest;

    use super::*;
    use crate::types::{fixed::FIXED_PRECISION, price::PriceRaw};

    #[rstest]
    fn test_calculate_from_map() {
        let synth = SyntheticInstrument::default();
        let mut inputs = HashMap::new();
        inputs.insert("BTC.BINANCE".to_string(), 100.0);
        inputs.insert("LTC.BINANCE".to_string(), 200.0);
        let price = synth.calculate_from_map(&inputs).unwrap();

        assert_eq!(price, Price::from("150.0"));
        assert_eq!(
            synth.formula,
            "(BTC.BINANCE + LTC.BINANCE) / 2.0".to_string()
        );
    }

    #[rstest]
    fn test_calculate() {
        let synth = SyntheticInstrument::default();
        let inputs = vec![100.0, 200.0];
        let price = synth.calculate(&inputs).unwrap();
        assert_eq!(price, Price::from("150.0"));
    }

    #[rstest]
    fn test_change_formula() {
        let mut synth = SyntheticInstrument::default();
        let new_formula = "(BTC.BINANCE + LTC.BINANCE) / 4";
        synth.change_formula(new_formula).unwrap();

        let mut inputs = HashMap::new();
        inputs.insert("BTC.BINANCE".to_string(), 100.0);
        inputs.insert("LTC.BINANCE".to_string(), 200.0);
        let price = synth.calculate_from_map(&inputs).unwrap();

        assert_eq!(price, Price::from("75.0"));
        assert_eq!(synth.formula, new_formula);
    }

    #[rstest]
    fn test_hyphenated_instrument_ids_preserve_raw_formula() {
        let comp1 = InstrumentId::from_str("ETHUSDC-PERP.BINANCE_FUTURES").unwrap();
        let comp2 = InstrumentId::from_str("ETH_USDC-PERP.HYPERLIQUID").unwrap();
        let components = vec![comp1, comp2];
        let raw_formula = format!("({comp1} + {comp2}) / 2.0");
        let symbol = Symbol::from("ETH-USDC");
        let synth = SyntheticInstrument::builder()
            .symbol(symbol)
            .price_precision(2)
            .components(components)
            .formula(&raw_formula)
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        let price = synth.calculate(&[100.0, 200.0]).unwrap();

        assert_eq!(price, Price::from("150.0"));
        assert_eq!(synth.formula, raw_formula);
    }

    #[rstest]
    fn test_hyphenated_instrument_ids_support_legacy_sanitized_formula() {
        let comp1 = InstrumentId::from_str("ETH-USDT-SWAP.OKX").unwrap();
        let comp2 = InstrumentId::from_str("ETH-USDC-PERP.HYPERLIQUID").unwrap();
        let components = vec![comp1, comp2];
        let legacy_formula = format!(
            "({} + {}) / 2.0",
            components[0].to_string().replace('-', "_"),
            components[1].to_string().replace('-', "_"),
        );
        let symbol = Symbol::from("ETH-USD");
        let synth = SyntheticInstrument::builder()
            .symbol(symbol)
            .price_precision(2)
            .components(components.clone())
            .formula(&legacy_formula)
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        let mut inputs = HashMap::new();
        inputs.insert(components[0].to_string(), 100.0);
        inputs.insert(components[1].to_string(), 200.0);
        let price = synth.calculate_from_map(&inputs).unwrap();

        assert_eq!(price, Price::from("150.0"));
        assert_eq!(synth.formula, legacy_formula);
    }

    #[rstest]
    fn test_slashed_instrument_ids_calculate_from_map() {
        let comp1 = InstrumentId::from_str("AUD/USD.SIM").unwrap();
        let comp2 = InstrumentId::from_str("NZD/USD.SIM").unwrap();
        let components = vec![comp1, comp2];
        let raw_formula = format!("({} + {}) / 2.0", components[0], components[1]);

        let synth = SyntheticInstrument::builder()
            .symbol(Symbol::from("FX-BASKET"))
            .price_precision(5)
            .components(components.clone())
            .formula(&raw_formula)
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        let mut inputs = HashMap::new();
        inputs.insert(components[0].to_string(), 0.65001);
        inputs.insert(components[1].to_string(), 0.59001);

        let price = synth.calculate_from_map(&inputs).unwrap();

        assert_eq!(price, Price::from("0.62001"));
        assert_eq!(synth.formula, raw_formula);
    }

    #[rstest]
    #[case(0)]
    #[case(5)]
    #[case(FIXED_PRECISION)]
    fn test_new_checked_constructs_exact_price_increment(#[case] price_precision: u8) {
        let components = vec![
            InstrumentId::from_str("BTC.BINANCE").unwrap(),
            InstrumentId::from_str("LTC.BINANCE").unwrap(),
        ];

        let synth = SyntheticInstrument::new_checked(
            Symbol::from("BTC-LTC"),
            price_precision,
            components,
            "BTC.BINANCE + LTC.BINANCE",
            0.into(),
            0.into(),
        )
        .unwrap();
        let expected_raw = PriceRaw::from(10_u8).pow(u32::from(FIXED_PRECISION - price_precision));

        assert_eq!(synth.price_precision, price_precision);
        assert_eq!(synth.price_increment.raw(), expected_raw);
        assert_eq!(synth.price_increment.precision, price_precision);
    }

    #[rstest]
    fn test_builder_matches_new_checked() {
        let components = vec![
            InstrumentId::from_str("BTC.BINANCE").unwrap(),
            InstrumentId::from_str("LTC.BINANCE").unwrap(),
        ];
        let positional = SyntheticInstrument::new_checked(
            Symbol::from("BTC-LTC"),
            3,
            components.clone(),
            "BTC.BINANCE + LTC.BINANCE",
            1.into(),
            2.into(),
        )
        .unwrap();
        let built = SyntheticInstrument::builder()
            .symbol(Symbol::from("BTC-LTC"))
            .price_precision(3)
            .components(components)
            .formula("BTC.BINANCE + LTC.BINANCE")
            .ts_event(1.into())
            .ts_init(2.into())
            .build()
            .unwrap();

        assert_eq!(
            serde_json::to_value(&positional).unwrap(),
            serde_json::to_value(&built).unwrap(),
        );
        assert_eq!(
            positional.calculate(&[100.0, 200.0]).unwrap(),
            built.calculate(&[100.0, 200.0]).unwrap(),
        );
    }

    #[rstest]
    fn test_builder_rejects_unknown_formula_symbol() {
        let components = vec![
            InstrumentId::from_str("BTC.BINANCE").unwrap(),
            InstrumentId::from_str("LTC.BINANCE").unwrap(),
        ];

        let error = SyntheticInstrument::builder()
            .symbol(Symbol::from("BTC-LTC"))
            .price_precision(2)
            .components(components)
            .formula("BTC.BINANCE + missing")
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap_err();

        assert!(matches!(
            &error,
            SyntheticInstrumentError::Expression { .. }
        ));
        assert_eq!(error.to_string(), "Unknown symbol `missing`");
    }

    #[rstest]
    fn test_new_checked_rejects_unknown_formula_symbol_with_expression_error() {
        let components = vec![
            InstrumentId::from_str("BTC.BINANCE").unwrap(),
            InstrumentId::from_str("LTC.BINANCE").unwrap(),
        ];

        let error = SyntheticInstrument::new_checked(
            Symbol::from("BTC-LTC"),
            2,
            components,
            "BTC.BINANCE + missing",
            0.into(),
            0.into(),
        )
        .unwrap_err();

        assert!(matches!(
            &error,
            SyntheticInstrumentError::Expression { .. }
        ));
        assert_eq!(error.to_string(), "Unknown symbol `missing`");
    }

    #[rstest]
    fn test_new_checked_rejects_excessive_expression_depth() {
        let formula = std::iter::repeat_n("1", 129)
            .collect::<Vec<_>>()
            .join(" + ");

        let error = SyntheticInstrument::new_checked(
            Symbol::from("DEEP"),
            2,
            Vec::new(),
            &formula,
            0.into(),
            0.into(),
        )
        .unwrap_err();

        assert!(matches!(
            &error,
            SyntheticInstrumentError::Expression { .. }
        ));
        assert_eq!(
            error.to_string(),
            "Expression nesting depth 129 exceeds maximum 128 (the top-level expression counts as one level)"
        );
    }

    #[rstest]
    #[case::fixed_precision_plus_one(FIXED_PRECISION + 1)]
    #[case::i8_min_boundary(128)]
    #[case::u8_max(u8::MAX)]
    fn test_new_checked_rejects_invalid_precision_with_validation_error(
        #[case] price_precision: u8,
    ) {
        let components = vec![
            InstrumentId::from_str("BTC.BINANCE").unwrap(),
            InstrumentId::from_str("LTC.BINANCE").unwrap(),
        ];

        let error = SyntheticInstrument::new_checked(
            Symbol::from("BTC-LTC"),
            price_precision,
            components,
            "BTC.BINANCE + LTC.BINANCE",
            0.into(),
            0.into(),
        )
        .unwrap_err();

        match &error {
            SyntheticInstrumentError::Validation(CorrectnessError::PredicateViolation {
                message,
            }) => {
                assert!(message.contains("precision"), "{message}");
            }
            _ => panic!("Expected validation error, received {error:?}"),
        }
    }

    #[rstest]
    fn test_serialization_roundtrip_rebuilds_formula() {
        let components = vec![
            InstrumentId::from_str("BTC.BINANCE").unwrap(),
            InstrumentId::from_str("LTC.BINANCE").unwrap(),
        ];
        let synth = SyntheticInstrument::builder()
            .symbol(Symbol::from("BTC-LTC"))
            .price_precision(3)
            .components(components.clone())
            .formula("BTC.BINANCE / LTC.BINANCE")
            .ts_event(11.into())
            .ts_init(22.into())
            .build()
            .unwrap();
        let json = serde_json::to_string(&synth).unwrap();

        let deserialized: SyntheticInstrument = serde_json::from_str(&json).unwrap();
        let price = deserialized.calculate(&[12.5, 2.0]).unwrap();

        assert_eq!(deserialized.id, synth.id);
        assert_eq!(deserialized.price_precision, 3);
        assert_eq!(deserialized.price_increment, Price::from("0.001"));
        assert_eq!(deserialized.components, components);
        assert_eq!(deserialized.formula, "BTC.BINANCE / LTC.BINANCE");
        assert_eq!(deserialized.ts_event, UnixNanos::from(11));
        assert_eq!(deserialized.ts_init, UnixNanos::from(22));
        assert_eq!(price.as_decimal(), rust_decimal_macros::dec!(6.25));
        assert_eq!(price.precision, 3);
    }

    #[rstest]
    fn test_deserialize_rejects_unknown_formula_symbol() {
        let synth = SyntheticInstrument::default();
        let payload = serde_json::to_string(&synth).unwrap().replace(
            "\"(BTC.BINANCE + LTC.BINANCE) / 2.0\"",
            "\"BTC.BINANCE + missing\"",
        );

        let error = serde_json::from_str::<SyntheticInstrument>(&payload).unwrap_err();

        assert!(
            error.to_string().contains("Unknown symbol `missing`"),
            "{error}",
        );
    }

    #[rstest]
    fn test_calculate_rejects_wrong_input_count() {
        let synth = SyntheticInstrument::default();
        let error = synth.calculate(&[100.0]).unwrap_err();
        match &error {
            SyntheticInstrumentError::InputCountMismatch { expected, actual } => {
                assert_eq!((*expected, *actual), (2, 1));
            }
            _ => panic!("Expected input count mismatch, received {error:?}"),
        }

        assert_eq!(error.to_string(), "Expected 2 input values, received 1");
    }

    #[rstest]
    fn test_change_formula_rejects_invalid_formula_without_mutation() {
        let mut synth = SyntheticInstrument::default();
        let original_formula = synth.formula.clone();
        let original_price = synth.calculate(&[100.0, 200.0]).unwrap();

        let error = synth.change_formula("BTC.BINANCE + missing").unwrap_err();
        let current_price = synth.calculate(&[100.0, 200.0]).unwrap();

        assert!(matches!(
            &error,
            SyntheticInstrumentError::Expression { .. }
        ));
        assert_eq!(error.to_string(), "Unknown symbol `missing`");
        assert_eq!(synth.formula, original_formula);
        assert_eq!(current_price, original_price);
    }

    #[rstest]
    fn test_calculate_from_map_rejects_missing_component() {
        let synth = SyntheticInstrument::default();
        let mut inputs = HashMap::new();
        inputs.insert("BTC.BINANCE".to_string(), 100.0);

        let error = synth.calculate_from_map(&inputs).unwrap_err();
        match &error {
            SyntheticInstrumentError::MissingInput { component_name } => {
                assert_eq!(component_name, "LTC.BINANCE");
            }
            _ => panic!("Expected missing input, received {error:?}"),
        }

        assert_eq!(
            error.to_string(),
            "Missing price for component: LTC.BINANCE",
        );
    }

    #[rstest]
    fn test_calculate_from_map_fallback_rejects_missing_component() {
        let count = MAX_INLINE_COMPONENTS + 2;
        let components: Vec<InstrumentId> = (0..count)
            .map(|i| InstrumentId::from(format!("C{i}.VENUE").as_str()))
            .collect();
        let terms: Vec<String> = components.iter().map(ToString::to_string).collect();
        let formula = terms.join(" + ");
        let missing_component = components.last().unwrap().to_string();

        let synth = SyntheticInstrument::builder()
            .symbol(Symbol::from("BIG"))
            .price_precision(2)
            .components(components.clone())
            .formula(&formula)
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();

        let mut inputs = HashMap::new();
        for component in components.iter().take(count - 1) {
            inputs.insert(component.to_string(), 10.0);
        }

        let error = synth.calculate_from_map(&inputs).unwrap_err();
        match &error {
            SyntheticInstrumentError::MissingInput { component_name } => {
                assert_eq!(component_name, &missing_component);
            }
            _ => panic!("Expected missing input, received {error:?}"),
        }

        assert_eq!(
            error.to_string(),
            format!("Missing price for component: {missing_component}"),
        );
    }

    #[rstest]
    fn test_calculate_rejects_invalid_price_result() {
        let mut synth = SyntheticInstrument::default();
        synth
            .change_formula("BTC.BINANCE / (LTC.BINANCE - LTC.BINANCE)")
            .unwrap();

        let error = synth.calculate(&[100.0, 100.0]).unwrap_err();
        match &error {
            SyntheticInstrumentError::InvalidPriceResult {
                source: CorrectnessError::InvalidValue { param, .. },
            } => {
                assert_eq!(param, "value");
            }
            _ => panic!("Expected invalid price result, received {error:?}"),
        }

        assert_eq!(
            error.to_string(),
            "Formula result produced invalid price: invalid f64 for 'value', was inf",
        );
    }

    #[rstest]
    fn test_is_valid_formula() {
        let synth = SyntheticInstrument::default();

        assert!(synth.is_valid_formula("(BTC.BINANCE + LTC.BINANCE) / 3"));
        assert!(!synth.is_valid_formula("UNKNOWN.VENUE + 1"));
        assert!(!synth.is_valid_formula(""));
    }

    #[rstest]
    #[case(f64::NAN, 100.0, "Non-finite input price")]
    #[case(100.0, f64::INFINITY, "Non-finite input price")]
    #[case(f64::NEG_INFINITY, 100.0, "Non-finite input price")]
    fn test_calculate_rejects_non_finite_inputs(
        #[case] a: f64,
        #[case] b: f64,
        #[case] expected_msg: &str,
    ) {
        let synth = SyntheticInstrument::default();
        let error = synth.calculate(&[a, b]).unwrap_err();
        match &error {
            SyntheticInstrumentError::NonFiniteInput { component_name, .. } => {
                assert!(["BTC.BINANCE", "LTC.BINANCE"].contains(&component_name.as_str()));
            }
            _ => panic!("Expected non-finite input, received {error:?}"),
        }

        assert!(error.to_string().contains(expected_msg), "{error}");
    }

    #[rstest]
    #[case("1 / (BTC.BINANCE - LTC.BINANCE)")]
    #[case("0 / (BTC.BINANCE - LTC.BINANCE)")]
    #[case("if(BTC.BINANCE == LTC.BINANCE, 1e30, 1)")]
    fn test_quote_rejects_invalid_mixed_corner_unless_guarded(#[case] formula: &str) {
        let mut synthetic = SyntheticInstrument::default();
        let inputs = [(2.0, 4.0), (1.0, 2.0)];
        synthetic.change_formula(formula).unwrap();

        let error = synthetic.calculate_quote(&inputs).unwrap_err();
        assert!(matches!(
            error,
            SyntheticInstrumentError::InvalidPriceResult { .. }
        ));

        synthetic
            .change_formula("x = BTC.BINANCE - LTC.BINANCE; if(x == 0, -1, 3 / x)")
            .unwrap();
        assert_eq!(
            synthetic.calculate_quote(&inputs).unwrap(),
            (Price::from("-1"), Price::from("3"))
        );
    }

    #[rstest]
    #[case("x = BTC.BINANCE - LTC.BINANCE; x = -x; x + x", "-14", "-2")]
    #[case("x = LTC.BINANCE; y = BTC.BINANCE - x; -y", "-7", "-1")]
    #[case("x = BTC.BINANCE / LTC.BINANCE; x", "1.2", "4.5")]
    fn test_quote_local_directions(#[case] formula: &str, #[case] bid: &str, #[case] ask: &str) {
        let mut synthetic = SyntheticInstrument::default();
        synthetic.change_formula(formula).unwrap();

        let quote = synthetic
            .calculate_quote(&[(6.0, 9.0), (2.0, 5.0)])
            .unwrap();

        assert_eq!(quote, (Price::from(bid), Price::from(ask)));
    }

    #[rstest]
    #[case(-0.0, 0.0)]
    #[case(0.0, -0.0)]
    fn test_quote_distinguishes_signed_zero(#[case] bid: f64, #[case] ask: f64) {
        let mut synthetic = SyntheticInstrument::default();
        synthetic
            .change_formula("if(1 / BTC.BINANCE < 0, LTC.BINANCE, -LTC.BINANCE)")
            .unwrap();

        let quote = synthetic
            .calculate_quote(&[(bid, ask), (1.0, 2.0)])
            .unwrap();

        assert_eq!(quote, (Price::from("-2.00"), Price::from("2.00")));
    }

    #[rstest]
    fn test_quote_limits_only_exhaustive_varying_inputs() {
        let components: Vec<_> = (0..9)
            .map(|i| InstrumentId::from(format!("C{i}.SIM").as_str()))
            .collect();
        let sum = components
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" + ");
        let mut synthetic = SyntheticInstrument::new_checked(
            Symbol::from("INDEX"),
            2,
            components,
            &sum,
            0.into(),
            0.into(),
        )
        .unwrap();
        let mut inputs = [(1.0, 2.0); 9];
        let expected = (Price::from("9.00"), Price::from("18.00"));
        assert_eq!(synthetic.calculate_quote(&inputs).unwrap(), expected);

        synthetic
            .change_formula(&format!("total = {sum}; total / 9"))
            .unwrap();
        assert_eq!(
            synthetic.calculate_quote(&inputs).unwrap(),
            (Price::from("1.00"), Price::from("2.00"))
        );

        for formula in [
            format!("total = {sum}; total - total"),
            format!("abs({sum})"),
        ] {
            synthetic.change_formula(&formula).unwrap();
            let error = synthetic.calculate_quote(&inputs).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Quote requires more than 8 varying inputs for exhaustive evaluation"
            );
        }

        inputs[0] = (1.0, 1.0);
        assert_eq!(
            synthetic.calculate_quote(&inputs).unwrap(),
            (Price::from("9.00"), Price::from("17.00"))
        );
    }

    #[rstest]
    #[case("1.2")]
    #[case("1.e2")]
    fn test_numeric_component_takes_precedence_over_literal(#[case] name: &str) {
        let synthetic = SyntheticInstrument::new_checked(
            Symbol::from("INDEX"),
            2,
            vec![InstrumentId::from(name)],
            name,
            0.into(),
            0.into(),
        )
        .unwrap();

        assert_eq!(synthetic.calculate(&[42.0]).unwrap(), Price::from("42.00"));
    }

    #[rstest]
    fn test_ambiguous_alias_requires_raw_component_ids() {
        let a = InstrumentId::from("A-B_C.SIM");
        let b = InstrumentId::from("A_B-C.SIM");
        let mut synthetic = SyntheticInstrument::new_checked(
            Symbol::from("INDEX"),
            2,
            vec![a, b],
            "A-B_C.SIM - A_B-C.SIM",
            0.into(),
            0.into(),
        )
        .unwrap();

        let error = synthetic.change_formula("A_B_C.SIM").unwrap_err();

        assert_eq!(
            error.to_string(),
            "Ambiguous component alias `A_B_C.SIM`, use the raw instrument ID"
        );
        assert_eq!(
            synthetic.calculate(&[7.0, 2.0]).unwrap(),
            Price::from("5.00")
        );
    }

    #[rstest]
    fn test_components_with_colliding_legacy_aliases_coexist() {
        let comp1 = InstrumentId::from_str("FOO-BAR.VENUE").unwrap();
        let comp2 = InstrumentId::from_str("FOO_BAR.VENUE").unwrap();
        let formula = format!("{comp1} + {comp2}");
        let synth = SyntheticInstrument::builder()
            .symbol(Symbol::from("TEST"))
            .price_precision(2)
            .components(vec![comp1, comp2])
            .formula(&formula)
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();
        let price = synth.calculate(&[100.0, 200.0]).unwrap();

        assert_eq!(price, Price::from("300.0"));
    }

    #[rstest]
    fn test_calculate_from_map_fallback_for_many_components() {
        let count = MAX_INLINE_COMPONENTS + 2;
        let components: Vec<InstrumentId> = (0..count)
            .map(|i| InstrumentId::from(format!("C{i}.VENUE").as_str()))
            .collect();
        let terms: Vec<String> = components.iter().map(ToString::to_string).collect();
        let formula = terms.join(" + ");

        let synth = SyntheticInstrument::builder()
            .symbol(Symbol::from("BIG"))
            .price_precision(2)
            .components(components.clone())
            .formula(&formula)
            .ts_event(0.into())
            .ts_init(0.into())
            .build()
            .unwrap();

        let mut inputs = HashMap::new();
        for component in &components {
            inputs.insert(component.to_string(), 10.0);
        }

        let price = synth.calculate_from_map(&inputs).unwrap();

        assert_eq!(price, Price::from("100.0"));
    }
}
