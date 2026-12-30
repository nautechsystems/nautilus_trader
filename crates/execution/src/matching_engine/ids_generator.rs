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

//! Identifier generation for the order matching engine.

use std::{cell::RefCell, fmt::Debug, rc::Rc};

use nautilus_common::cache::{Cache, VenueOrderIdOwnershipError};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::OmsType,
    identifiers::{PositionId, TradeId, Venue, VenueOrderId},
    orders::{Order, OrderAny},
};

// FNV-1a 64-bit constants (see http://www.isthe.com/chongo/tech/comp/fnv/).
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
const TRADE_ID_COUNTER_START: usize = 19;

/// Generates venue order, position, and trade identifiers.
pub struct IdsGenerator {
    venue: Venue,
    raw_id: u32,
    oms_type: OmsType,
    use_random_ids: bool,
    use_position_ids: bool,
    cache: Rc<RefCell<Cache>>,
    position_count: usize,
    order_count: usize,
    execution_count: usize,
}

impl Debug for IdsGenerator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(IdsGenerator))
            .field("venue", &self.venue)
            .field("raw_id", &self.raw_id)
            .finish()
    }
}

impl IdsGenerator {
    /// Creates a new identifier generator.
    pub const fn new(
        venue: Venue,
        oms_type: OmsType,
        raw_id: u32,
        use_random_ids: bool,
        use_position_ids: bool,
        cache: Rc<RefCell<Cache>>,
    ) -> Self {
        Self {
            venue,
            raw_id,
            oms_type,
            cache,
            use_random_ids,
            use_position_ids,
            position_count: 0,
            order_count: 0,
            execution_count: 0,
        }
    }

    /// Resets all identifier counters.
    pub const fn reset(&mut self) {
        self.position_count = 0;
        self.order_count = 0;
        self.execution_count = 0;
    }

    /// Retrieves or generates a unique venue order ID for the given order.
    ///
    /// # Errors
    ///
    /// Returns an error if ID generation fails.
    pub fn get_venue_order_id(&mut self, order: &OrderAny) -> anyhow::Result<VenueOrderId> {
        // Check existing on order
        if let Some(venue_order_id) = order.venue_order_id() {
            return Ok(venue_order_id);
        }

        // Check existing in cache
        if let Some(venue_order_id) = self.cache.borrow().venue_order_id(&order.client_order_id()) {
            return Ok(venue_order_id.to_owned());
        }

        let client_order_id = order.client_order_id();
        let mut conflict_count = 0_usize;

        loop {
            let venue_order_id = self.try_generate_venue_order_id()?;
            let claim_result = self.cache.borrow_mut().add_venue_order_id(
                &client_order_id,
                &venue_order_id,
                false,
            );

            match claim_result {
                Ok(()) => {
                    if conflict_count > 0 {
                        log::info!(
                            "Allocated venue order ID {venue_order_id} for {client_order_id} after \
                             probing past {conflict_count} ownership conflicts"
                        );
                    }

                    return Ok(venue_order_id);
                }
                Err(e) => {
                    let Some(conflict) = e.downcast_ref::<VenueOrderIdOwnershipError>() else {
                        return Err(e);
                    };

                    if conflict_count == 0 {
                        log::error!(
                            "Generated venue order ID conflict: candidate={}, existing_owner={}, \
                             claimant={}",
                            conflict.venue_order_id,
                            conflict.existing_client_order_id,
                            conflict.claimant_client_order_id,
                        );
                    }

                    conflict_count += 1;
                }
            }
        }
    }

    /// Retrieves or generates a position ID for the given order.
    ///
    /// # Panics
    ///
    /// Panics if hedging mode is active, `generate` is `Some(false)`, and no cached position ID is
    /// available.
    pub fn get_position_id(
        &mut self,
        order: &OrderAny,
        generate: Option<bool>,
    ) -> Option<PositionId> {
        let generate = generate.unwrap_or(true);

        if self.oms_type == OmsType::Hedging {
            {
                let cache = self.cache.as_ref().borrow();
                let position_id_result = cache.position_id(&order.client_order_id());
                if let Some(position_id) = position_id_result {
                    return Some(position_id.to_owned());
                }
            }

            if generate {
                self.generate_venue_position_id()
            } else {
                panic!(
                    "Position id should be generated. Hedging Oms type order matching engine doesn't exist in cache."
                )
            }
        } else {
            // Netting OMS (position id will be derived from instrument and strategy)
            let cache = self.cache.as_ref().borrow();
            let positions_open = cache.positions_open(
                None,
                Some(&order.instrument_id()),
                Some(&order.strategy_id()),
                None,
                None,
            );
            positions_open.first().map(|position| position.id)
        }
    }

    /// Advances the execution counter as if a trade ID was generated.
    pub(crate) const fn skip_trade_id(&mut self) {
        self.execution_count += 1;
    }

    /// Generates a deterministic trade ID.
    ///
    /// # Panics
    ///
    /// Panics if overflow checks are enabled and the execution counter overflows, or if the
    /// generated trade ID exceeds 36 characters.
    pub fn generate_trade_id(&mut self, ts_init: UnixNanos) -> TradeId {
        self.execution_count += 1;

        // Trade IDs are always deterministic; `use_random_ids` only affects
        // venue order IDs and position IDs. A bounded FNV-1a hash of
        // `(venue, raw_id, ts_init)` keeps the ID under the 36-character
        // `TradeId` cap for arbitrary-length venue names; `ts_init` protects
        // against collisions after `reset()` rewinds `execution_count`, and
        // the trailing counter distinguishes multiple fills at the same ts.
        let hash = fnv1a_trade_id_hash(self.venue, self.raw_id, ts_init.as_u64());
        let mut value = [0_u8; TRADE_ID_COUNTER_START + usize::BITS as usize];
        value[..2].copy_from_slice(b"T-");

        for (index, byte) in value[2..18].iter_mut().enumerate() {
            let shift = (15 - index) * 4;
            *byte = HEX_DIGITS[((hash >> shift) & 0x0f) as usize];
        }

        value[18] = b'-';

        let mut counter = self.execution_count;
        let mut digit_start = value.len();
        loop {
            digit_start -= 1;
            value[digit_start] = b'0' + (counter % 10) as u8;
            counter /= 10;
            if counter == 0 {
                break;
            }
        }

        let digit_count = value.len() - digit_start;
        let padding = 3_usize.saturating_sub(digit_count);
        let value_len = TRADE_ID_COUNTER_START + padding + digit_count;
        value[TRADE_ID_COUNTER_START..TRADE_ID_COUNTER_START + padding].fill(b'0');
        value.copy_within(digit_start.., TRADE_ID_COUNTER_START + padding);

        let value =
            std::str::from_utf8(&value[..value_len]).expect("trade ID bytes should be valid ASCII");
        TradeId::from(value)
    }

    /// Generates a venue position ID when position IDs are enabled.
    ///
    /// Skips IDs held by cached positions, including closed positions.
    pub fn generate_venue_position_id(&mut self) -> Option<PositionId> {
        if !self.use_position_ids {
            return None;
        }

        loop {
            self.position_count += 1;

            let position_id = if self.use_random_ids {
                PositionId::new(UUID4::new().to_string())
            } else {
                PositionId::new(
                    format!("{}-{}-{}", self.venue, self.raw_id, self.position_count).as_str(),
                )
            };

            if !self.cache.borrow().position_exists(&position_id) {
                return Some(position_id);
            }
        }
    }

    fn try_generate_venue_order_id(&mut self) -> anyhow::Result<VenueOrderId> {
        self.order_count = self
            .order_count
            .checked_add(1)
            .ok_or_else(|| anyhow::anyhow!("Venue order ID counter exhausted"))?;

        if self.use_random_ids {
            Ok(VenueOrderId::new(UUID4::new().to_string()))
        } else {
            Ok(VenueOrderId::new(
                format!("{}-{}-{}", self.venue, self.raw_id, self.order_count).as_str(),
            ))
        }
    }
}

fn fnv1a_trade_id_hash(venue: Venue, raw_id: u32, ts_init_ns: u64) -> u64 {
    let mut hash: u64 = FNV_OFFSET_BASIS;

    for bytes in [
        venue.as_str().as_bytes(),
        b"\x1f",
        &raw_id.to_le_bytes(),
        b"\x1f",
        &ts_init_ns.to_le_bytes(),
    ] {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(FNV_PRIME);
        }
    }

    hash
}

#[cfg(test)]
#[path = "../../tests/common/ids_generator.rs"]
mod fixtures;

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::cache::Cache;
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        enums::OmsType,
        identifiers::Venue,
        orders::{Order, OrderAny},
    };
    use rstest::rstest;

    use super::fixtures::*;

    #[rstest]
    fn test_get_venue_order_id_fails_when_counter_is_exhausted(market_order_buy: OrderAny) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let mut ids_generator = get_ids_generator(Rc::clone(&cache), true, OmsType::Netting);
        ids_generator.order_count = usize::MAX;

        let error = ids_generator
            .get_venue_order_id(&market_order_buy)
            .unwrap_err();

        assert!(error.to_string().contains("counter exhausted"));
        assert_eq!(
            cache
                .borrow()
                .venue_order_id(&market_order_buy.client_order_id()),
            None
        );
    }

    #[rstest]
    #[case(8, "T-5c080ffb681dc0d4-009")]
    #[case(9, "T-5c080ffb681dc0d4-010")]
    #[case(98, "T-5c080ffb681dc0d4-099")]
    #[case(99, "T-5c080ffb681dc0d4-100")]
    #[case(998, "T-5c080ffb681dc0d4-999")]
    #[case(999, "T-5c080ffb681dc0d4-1000")]
    fn test_generate_trade_id_counter_width(
        #[case] execution_count: usize,
        #[case] expected: &str,
    ) {
        let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
        generator.execution_count = execution_count;

        let trade_id = generator.generate_trade_id(UnixNanos::from(1_700_000_000_000_000_000_u64));

        assert_eq!(trade_id.as_str(), expected);
    }

    #[cfg(target_pointer_width = "64")]
    #[rstest]
    fn test_generate_trade_id_accepts_maximum_length() {
        let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
        generator.execution_count = 99_999_999_999_999_998;

        let trade_id = generator.generate_trade_id(UnixNanos::from(1_700_000_000_000_000_000_u64));

        assert_eq!(trade_id.as_str(), "T-5c080ffb681dc0d4-99999999999999999");
        assert_eq!(trade_id.as_str().len(), 36);
    }

    #[cfg(target_pointer_width = "64")]
    #[rstest]
    #[case(99_999_999_999_999_999, 37)]
    #[case(9_999_999_999_999_999_998, 38)]
    #[case(usize::MAX - 1, 39)]
    fn test_generate_trade_id_preserves_length_validation(
        #[case] execution_count: usize,
        #[case] expected_length: usize,
    ) {
        let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
        generator.execution_count = execution_count;
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            generator.generate_trade_id(UnixNanos::from(1_700_000_000_000_000_000_u64));
        }))
        .expect_err("an oversized trade ID should fail validation");

        let message = panic
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| panic.downcast_ref::<&str>().copied())
            .expect("trade ID validation should panic with a string message");

        assert!(
            message.contains(&format!(
                "String exceeds maximum length of 36 characters, was {expected_length}"
            )),
            "unexpected trade ID validation panic: {message}",
        );
        assert_eq!(generator.execution_count, execution_count + 1);

        generator.reset();
        let trade_id = generator.generate_trade_id(UnixNanos::from(1_700_000_000_000_000_000_u64));
        assert_eq!(trade_id.as_str(), "T-5c080ffb681dc0d4-001");
    }

    #[rstest]
    fn test_skip_trade_id_matches_a_generated_trade_id() {
        let ts_init = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let mut generated = build_ids_generator(Venue::from("BINANCE"), 1);
        let mut skipped = build_ids_generator(Venue::from("BINANCE"), 1);

        generated.generate_trade_id(ts_init);
        skipped.skip_trade_id();

        assert_eq!(
            skipped.generate_trade_id(ts_init),
            generated.generate_trade_id(ts_init)
        );
    }

    #[rstest]
    fn test_generate_trade_id_preserves_counter_overflow_semantics() {
        let expected = std::panic::catch_unwind(|| {
            let mut counter = std::hint::black_box(usize::MAX);
            counter += 1;
            counter
        });

        let mut generator = build_ids_generator(Venue::from("BINANCE"), 1);
        generator.execution_count = usize::MAX;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            generator.generate_trade_id(UnixNanos::from(1_700_000_000_000_000_000_u64))
        }));

        match (expected, result) {
            (Ok(expected_count), Ok(trade_id)) => {
                assert_eq!(trade_id.as_str(), "T-5c080ffb681dc0d4-000");
                assert_eq!(generator.execution_count, expected_count);
            }
            (Err(_), Err(panic)) => {
                let message = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .expect("counter overflow should panic with a string message");

                assert!(
                    message.contains("attempt to add with overflow"),
                    "unexpected execution counter overflow panic: {message}",
                );
                assert_eq!(generator.execution_count, usize::MAX);
            }
            (Ok(_), Err(_)) => panic!("execution counter unexpectedly used checked overflow"),
            (Err(_), Ok(_)) => panic!("execution counter unexpectedly used unchecked overflow"),
        }
    }
}
