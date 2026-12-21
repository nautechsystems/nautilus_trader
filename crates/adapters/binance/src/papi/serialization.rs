// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

use std::borrow::Cow;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, de};

const NULL_PREVENTION_VALUE: &str = "null";

pub(super) fn deserialize_exact_decimal<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    let StringToken(value) = StringToken::deserialize(deserializer)?;
    Decimal::from_str_exact(&value).map_err(de::Error::custom)
}

pub(super) fn deserialize_optional_exact_decimal<'de, D>(
    deserializer: D,
) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    parse_optional_exact_decimal(Option::<StringToken<'_>>::deserialize(deserializer)?)
}

pub(super) fn deserialize_child_order_id<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<StringToken<'_>>::deserialize(deserializer)?
        .filter(|value| !value.0.is_empty())
        .map(|value| {
            value
                .0
                .parse()
                .map_err(|_| de::Error::custom("Invalid PAPI child order ID"))
        })
        .transpose()
}

pub(super) fn deserialize_optional_prevented_match_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<StringToken<'_>>::deserialize(deserializer)?;
    Ok(value
        .filter(|value| value.0 != NULL_PREVENTION_VALUE)
        .map(|value| value.0.into_owned()))
}

pub(super) fn deserialize_optional_prevented_qty<'de, D>(
    deserializer: D,
) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<StringToken<'_>>::deserialize(deserializer)?;
    parse_optional_exact_decimal(value.filter(|value| value.0 != NULL_PREVENTION_VALUE))
}

fn parse_optional_exact_decimal<E: de::Error>(
    value: Option<StringToken<'_>>,
) -> Result<Option<Decimal>, E> {
    value
        .filter(|value| !value.0.is_empty())
        .map(|value| Decimal::from_str_exact(&value.0).map_err(E::custom))
        .transpose()
}

#[derive(Deserialize)]
#[serde(transparent)]
struct StringToken<'a>(#[serde(borrow)] Cow<'a, str>);
