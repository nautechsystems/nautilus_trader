FROM public.ecr.aws/docker/library/rust:1.100.1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS rust-toolchain

# Pin to specific digest for supply-chain security (python:3.13-slim as of 2026-08-23).
# Keep the version tag: scripts/ci/check-docker-toolchain-pins.bash treats it as the
# canonical Docker Python version and aligns the site-packages paths below to it.
FROM public.ecr.aws/docker/library/python:3.13-slim@sha256:ffb752e139c0a19692a43af8d8523b274222dd68eebad5d583b45c2201c6e30a AS base
ENV PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1 \
    PIP_NO_CACHE_DIR=off \
    PIP_DISABLE_PIP_VERSION_CHECK=on \
    PIP_DEFAULT_TIMEOUT=100 \
    PYO3_PYTHON="/usr/local/bin/python3" \
    PYSETUP_PATH="/opt/pysetup" \
    CARGO_HOME="/usr/local/cargo" \
    RUSTUP_HOME="/usr/local/rustup" \
    CC="clang"
ENV PATH="/root/.local/bin:/usr/local/cargo/bin:$PATH"
WORKDIR $PYSETUP_PATH

FROM base AS builder

# Install build deps
RUN apt-get update && \
    apt-get install -y curl clang lld git make pkg-config patchelf && \
    apt-get clean && \
    rm -rf /var/lib/apt/lists/*

# Install Rust
COPY --from=rust-toolchain /usr/local/cargo /usr/local/cargo
COPY --from=rust-toolchain /usr/local/rustup /usr/local/rustup

# Install UV
COPY --from=ghcr.io/astral-sh/uv:0.13.10@sha256:a3ea1357342c1a4bf9a0c53a3deb1b55379aefa037338d8113d5771efa01774f \
  /uv /uvx /root/.local/bin/

COPY python/pyproject.toml python/uv.lock ./python/
RUN cd python && uv sync --locked --group dev --no-install-project

COPY .cargo/config.toml ./.cargo/
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY patches ./patches
COPY examples/tutorials ./examples/tutorials
COPY README.md ./
COPY scripts/package-version.sh ./scripts/
COPY python/LICENSE ./python/
COPY python/nautilus_trader ./python/nautilus_trader
ARG CARGO_BUILD_JOBS=2
ARG CARGO_PROFILE_RELEASE_LTO
ARG TARGETARCH
ARG TARGETVARIANT
RUN --mount=type=cache,id=nautilus-registry-$TARGETARCH$TARGETVARIANT,target=/usr/local/cargo/registry,sharing=locked \
    bash scripts/package-version.sh --check > /dev/null && \
    cd python && uv run --no-sync maturin build --locked --release --out ../dist
RUN uv pip install --system dist/*.whl
RUN find /usr/local/lib/python3.13/site-packages -name "*.pyc" -exec rm -f {} \;

# Final application image
FROM base AS application

COPY --from=builder /usr/local/lib/python3.13/site-packages /usr/local/lib/python3.13/site-packages
COPY --from=builder /usr/local/bin/ /usr/local/bin/
