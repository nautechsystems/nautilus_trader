# -------------------------------------------------------------------------------------------------
#  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
#  https://nautechsystems.io
#
#  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
#  You may not use this file except in compliance with the License.
#  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
#
#  Unless required by applicable law or agreed to in writing, software
#  distributed under the License is distributed on an "AS IS" BASIS,
#  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
#  See the License for the specific language governing permissions and
#  limitations under the License.
# -------------------------------------------------------------------------------------------------
"""
Test configs behavior.
"""

import pytest

from nautilus_trader import infrastructure
from nautilus_trader.infrastructure import PostgresCacheConfig
from nautilus_trader.infrastructure import RedisCacheConfig
from nautilus_trader.infrastructure import RedisMessageBusConfig


@pytest.mark.parametrize("config_type", [RedisCacheConfig, RedisMessageBusConfig])
def test_redis_config_defaults(config_type) -> None:
    """
    Test Redis backend config defaults.
    """
    config = config_type()

    assert config.host is None
    assert config.port is None
    assert config.username is None
    assert config.password is None
    assert config.ssl is False
    assert config.connection_timeout == 20
    assert config.response_timeout == 20
    assert config.number_of_retries == 100
    assert config.exponent_base == 2
    assert config.max_delay == 1000
    assert config.factor == 2


@pytest.mark.parametrize("config_type", [RedisCacheConfig, RedisMessageBusConfig])
def test_redis_config_accepts_explicit_kwargs(config_type) -> None:
    """
    Test Redis backend config accepts explicit kwargs.
    """
    config = config_type(
        host="redis.example.com",
        port=6380,
        username="user",
        password="secret",
        ssl=True,
        connection_timeout=7,
        response_timeout=8,
        number_of_retries=9,
        exponent_base=3,
        max_delay=10,
        factor=4,
    )

    assert config.host == "redis.example.com"
    assert config.port == 6380
    assert config.username == "user"
    assert config.password == "secret"
    assert config.ssl is True
    assert config.connection_timeout == 7
    assert config.response_timeout == 8
    assert config.number_of_retries == 9
    assert config.exponent_base == 3
    assert config.max_delay == 10
    assert config.factor == 4


@pytest.mark.parametrize("config_type", [RedisCacheConfig, RedisMessageBusConfig])
@pytest.mark.parametrize("password", [None, ""])
def test_redis_config_rejects_username_without_password(config_type, password) -> None:
    """
    Reject Redis configs that supply a username without a password.
    """
    with pytest.raises(ValueError, match="username supplied without password"):
        config_type(username="user", password=password)


def test_postgres_cache_config_defaults() -> None:
    """
    Test postgres cache config defaults.
    """
    config = PostgresCacheConfig()

    assert config.host is None
    assert config.port is None
    assert config.username is None
    assert config.password is None
    assert config.database is None


def test_postgres_cache_config_accepts_explicit_kwargs() -> None:
    """
    Test postgres cache config accepts explicit kwargs.
    """
    config = PostgresCacheConfig(
        host="postgres.example.com",
        port=5433,
        username="user",
        password="secret",
        database="nautilus",
    )

    assert config.host == "postgres.example.com"
    assert config.port == 5433
    assert config.username == "user"
    assert config.password == "secret"
    assert config.database == "nautilus"


@pytest.mark.parametrize(
    "name",
    ["RedisCacheDatabase", "PostgresCacheDatabase", "RedisMessageBusBacking"],
)
def test_infrastructure_does_not_expose_concrete_backends(name: str) -> None:
    """
    Keep backend operations behind the native factory boundary.
    """
    assert not hasattr(infrastructure, name)
