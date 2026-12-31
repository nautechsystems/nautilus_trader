# Infrastructure Integration Tests

This directory contains infrastructure integration tests that require external services.

## Service requirements

All required services are defined in `.docker/docker-compose.yml`.

The integration tests require the following services to be running:

- PostgreSQL on `localhost:5432`
- Redis on `localhost:6379`

### Service configuration

- **PostgreSQL**: Username `nautilus`, Password `pass`, Database `nautilus`
- **Redis**: Default configuration, no authentication
- **PgAdmin** (Optional): Available at `http://localhost:5051` (<admin@mail.com> / admin)

## Running integration test services

Use the following make targets to manage the services:

### Initial setup

```bash
make init-services  # Start containers and initialize database schema
```

### Managing services

```bash
make stop-services   # Stop development services (preserves data)
make start-services  # Start development services (without reinitializing database)
make purge-services  # Remove everything including data volumes
```

### Typical workflow

1. First time: `make init-services`
2. Stop when done: `make stop-services`
3. Resume work: `make start-services`
4. Clean slate: `make purge-services` then `make init-services`

## Running tests

Start the services first. Run these commands from the repository root.

### Python infrastructure integration tests

The Python tests require the test dependencies and a built extension module. Pytest skips them when Redis or
PostgreSQL is not reachable.

```bash
make sync
make build-debug
uv run --project python --no-sync pytest python/tests/integration/test_live_node_cache.py
```

### Rust infrastructure integration tests

The Rust integration tests are located in `crates/infrastructure/tests/` and require the same services.

```bash
# Run the Rust integration tests (includes Redis, PostgreSQL, and DeFi tests)
cargo nextest run --test integration --no-fail-fast --cargo-profile nextest -p nautilus-infrastructure --features redis,postgres,defi

# Run the same tests with output visible for debugging
cargo nextest run --test integration --no-fail-fast --cargo-profile nextest -p nautilus-infrastructure --features redis,postgres,defi --no-capture

# Run only Redis integration tests
cargo nextest run --test integration --no-fail-fast --cargo-profile nextest -p nautilus-infrastructure --features redis,postgres,defi -E 'test(redis)'

# Run only PostgreSQL integration tests
cargo nextest run --test integration --no-fail-fast --cargo-profile nextest -p nautilus-infrastructure --features redis,postgres,defi -E 'test(postgres)'
```

**Note**: The examples enable the Redis, PostgreSQL, and DeFi feature flags together to avoid a rebuild.
Some Redis tests compile only without `defi`. To run them, use `--features redis,postgres`.

Except for the DeFi tests, Rust infrastructure integration tests are marked with `#[cfg(target_os = "linux")]` and will only run on Linux.
The nextest test groups in `.config/nextest.toml` prevent tests that share database state from running concurrently.

`make cargo-test-crate-nautilus-infrastructure` runs only the crate's library tests, not these integration tests.
