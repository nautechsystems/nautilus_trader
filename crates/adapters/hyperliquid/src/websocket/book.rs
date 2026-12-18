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

//! Typed tracking of venue book streams shared by deltas and depth uses.
//!
//! One venue book subscription per coin serves both order book deltas and
//! depth snapshots. This registry records which logical uses are active and
//! the precision options the stream was opened with, so that:
//!
//! - only the first logical use sends a venue subscribe (first-wins options),
//! - releasing one use keeps the stream while another use remains,
//! - reconnect and unsubscribe replay the original subscription shape instead
//!   of a lossy default reconstructed from topic text.

use std::sync::Arc;

use dashmap::{DashMap, mapref::entry::Entry};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::error::HyperliquidWsError;

#[derive(Debug)]
pub(crate) struct PendingBookWrite {
    pub(crate) cancel: CancellationToken,
    pub(super) completion: tokio::sync::oneshot::Receiver<Result<(), HyperliquidWsError>>,
}

impl PendingBookWrite {
    pub(crate) async fn wait(self) -> Result<(), HyperliquidWsError> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => Ok(()),
            result = self.completion => {
                result.map_err(|e| HyperliquidWsError::ChannelSend(e.to_string()))?
            }
        }
    }
}

/// A logical use of a venue book stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BookStreamUse {
    Deltas,
    Depth,
}

/// Venue precision options for a book subscription.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BookStreamOptions {
    pub n_sig_figs: Option<u32>,
    pub mantissa: Option<u32>,
}

/// Records whether registration added a use and whether it needs a venue subscribe,
/// along with the original precision options and any mismatch with the requested options.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BookStreamRegistration {
    pub subscribe: bool,
    pub new_use: bool,
    pub options: BookStreamOptions,
    pub options_mismatch: bool,
}

/// Outcome of releasing a logical use: unsubscribe the venue stream with its
/// original options, or retain it because another use remains.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BookStreamRelease {
    Unsubscribe(BookStreamOptions),
    Retained,
}

#[derive(Debug)]
struct BookStreamEntry {
    options: BookStreamOptions,
    deltas: bool,
    depth: bool,
}

impl BookStreamEntry {
    fn stream_use_mut(&mut self, stream_use: BookStreamUse) -> &mut bool {
        match stream_use {
            BookStreamUse::Deltas => &mut self.deltas,
            BookStreamUse::Depth => &mut self.depth,
        }
    }
}

/// Registry of active venue book streams keyed by coin, shared across
/// client clones.
#[derive(Clone, Debug, Default)]
pub(crate) struct BookStreamRegistry {
    streams: Arc<DashMap<Ustr, BookStreamEntry>>,
}

impl BookStreamRegistry {
    pub(crate) fn contains_key(&self, coin: &Ustr) -> bool {
        self.streams.contains_key(coin)
    }

    /// Records a logical use of the coin's book stream.
    pub(crate) fn register(
        &self,
        coin: Ustr,
        stream_use: BookStreamUse,
        options: BookStreamOptions,
    ) -> BookStreamRegistration {
        match self.streams.entry(coin) {
            Entry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                let new_use = !std::mem::replace(entry.stream_use_mut(stream_use), true);
                BookStreamRegistration {
                    subscribe: false,
                    new_use,
                    options: entry.options,
                    options_mismatch: options != entry.options,
                }
            }
            Entry::Vacant(vacant) => {
                vacant.insert(BookStreamEntry {
                    options,
                    deltas: stream_use == BookStreamUse::Deltas,
                    depth: stream_use == BookStreamUse::Depth,
                });
                BookStreamRegistration {
                    subscribe: true,
                    new_use: true,
                    options,
                    options_mismatch: false,
                }
            }
        }
    }

    /// Releases a logical use of the coin's book stream.
    ///
    /// An untracked coin releases as `Unsubscribe` with default options,
    /// mirroring the pre-registry behavior of always sending the venue
    /// unsubscribe.
    pub(crate) fn release(&self, coin: &Ustr, stream_use: BookStreamUse) -> BookStreamRelease {
        match self.streams.entry(*coin) {
            Entry::Occupied(mut occupied) => {
                let entry = occupied.get_mut();
                *entry.stream_use_mut(stream_use) = false;

                if entry.deltas || entry.depth {
                    BookStreamRelease::Retained
                } else {
                    let options = entry.options;
                    occupied.remove();
                    BookStreamRelease::Unsubscribe(options)
                }
            }
            Entry::Vacant(_) => BookStreamRelease::Unsubscribe(BookStreamOptions::default()),
        }
    }

    /// Returns the precision options of the coin's active stream, if tracked.
    pub(crate) fn options(&self, coin: &Ustr) -> Option<BookStreamOptions> {
        self.streams.get(coin).map(|entry| entry.options)
    }

    /// Removes a coin's tracked stream entry without sending an unsubscribe.
    pub(crate) fn remove(&self, coin: &Ustr) {
        self.streams.remove(coin);
    }

    /// Clears all tracked streams.
    ///
    /// Called on connect: a fresh socket has no venue-side subscriptions, so
    /// stale entries must not gate the venue subscribe for re-subscriptions.
    pub(crate) fn clear(&self) {
        self.streams.clear();
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    fn options(n_sig_figs: Option<u32>, mantissa: Option<u32>) -> BookStreamOptions {
        BookStreamOptions {
            n_sig_figs,
            mantissa,
        }
    }

    #[rstest]
    fn first_register_subscribes_with_requested_options() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");

        let registration = registry.register(coin, BookStreamUse::Deltas, options(Some(5), None));

        assert!(registration.subscribe);
        assert!(registration.new_use);
        assert!(!registration.options_mismatch);
        assert_eq!(registration.options, options(Some(5), None));
        assert_eq!(registry.options(&coin), Some(options(Some(5), None)));
    }

    #[rstest]
    fn second_use_shares_stream_and_reports_option_mismatch() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");
        registry.register(coin, BookStreamUse::Deltas, options(Some(5), Some(2)));

        let registration = registry.register(coin, BookStreamUse::Depth, options(None, None));

        assert!(!registration.subscribe);
        assert!(registration.new_use);
        assert!(registration.options_mismatch);
        assert_eq!(registration.options, options(Some(5), Some(2)));
    }

    #[rstest]
    fn matching_options_do_not_report_mismatch() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");
        registry.register(coin, BookStreamUse::Deltas, options(Some(5), None));

        let registration = registry.register(coin, BookStreamUse::Depth, options(Some(5), None));

        assert!(!registration.subscribe);
        assert!(!registration.options_mismatch);
    }

    #[rstest]
    fn re_registering_same_use_is_idempotent() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");
        registry.register(coin, BookStreamUse::Deltas, options(None, None));

        let registration = registry.register(coin, BookStreamUse::Deltas, options(None, None));

        assert!(!registration.subscribe);
        assert!(!registration.new_use);
        assert_eq!(
            registry.release(&coin, BookStreamUse::Deltas),
            BookStreamRelease::Unsubscribe(options(None, None)),
        );
    }

    #[rstest]
    fn releasing_one_use_retains_stream_for_the_other() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");
        registry.register(coin, BookStreamUse::Deltas, options(Some(5), None));
        registry.register(coin, BookStreamUse::Depth, options(Some(5), None));

        assert_eq!(
            registry.release(&coin, BookStreamUse::Deltas),
            BookStreamRelease::Retained,
        );
        assert_eq!(registry.options(&coin), Some(options(Some(5), None)));
        assert_eq!(
            registry.release(&coin, BookStreamUse::Depth),
            BookStreamRelease::Unsubscribe(options(Some(5), None)),
        );
        assert_eq!(registry.options(&coin), None);
    }

    #[rstest]
    fn releasing_use_that_was_never_registered_retains_stream() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");
        registry.register(coin, BookStreamUse::Deltas, options(None, None));

        assert_eq!(
            registry.release(&coin, BookStreamUse::Depth),
            BookStreamRelease::Retained,
        );
        assert_eq!(registry.options(&coin), Some(options(None, None)));
    }

    #[rstest]
    fn releasing_untracked_coin_unsubscribes_with_default_options() {
        let registry = BookStreamRegistry::default();
        let coin = Ustr::from("BTC");

        assert_eq!(
            registry.release(&coin, BookStreamUse::Deltas),
            BookStreamRelease::Unsubscribe(BookStreamOptions::default()),
        );
    }

    #[rstest]
    fn clear_removes_all_tracked_streams() {
        let registry = BookStreamRegistry::default();
        registry.register(
            Ustr::from("BTC"),
            BookStreamUse::Deltas,
            options(Some(5), None),
        );
        registry.register(Ustr::from("ETH"), BookStreamUse::Depth, options(None, None));

        registry.clear();

        assert_eq!(registry.options(&Ustr::from("BTC")), None);
        assert!(
            registry
                .register(
                    Ustr::from("BTC"),
                    BookStreamUse::Deltas,
                    options(None, None)
                )
                .subscribe
        );
    }
}
