# Image for Anthropic's OSS Scanner (https://github.com/anthropics/oss-scanner).
# The scanner builds this with network access and then scans with none, so
# everything the build, the tests and a local server need is fetched here.
# Nothing deploys from this file; the production image is the root Dockerfile.

# RUST_VER: keep in step with rust-version in Cargo.toml.
FROM docker.io/library/rust:1.98.1-trixie

# Two full builds with full debug info outgrow the disk; line tables keep
# file:line in backtraces at about half the size. lld and a cap on parallel
# jobs keep the links inside the scanner's 8 GB of memory.
ENV DEBIAN_FRONTEND=noninteractive \
    CARGO_TERM_COLOR=never \
    CARGO_PROFILE_DEV_DEBUG=line-tables-only \
    CARGO_BUILD_RUSTFLAGS="-C link-arg=-fuse-ld=lld" \
    CARGO_BUILD_JOBS=4 \
    RUST_BACKTRACE=1

# cmake builds grpcio-sys for the Spanner backend. libmariadb and libpq are the
# MySQL and Postgres client libraries. python3-dev is for the py_verifier
# feature, which embeds Python to verify FxA OAuth tokens with PyFxA.
# mariadb-server lets the MySQL unit tests and a local server run offline.
RUN apt-get -q update && apt-get -q install -y --no-install-recommends \
        cmake lld pkg-config libssl-dev libmariadb-dev-compat libpq-dev \
        python3 python3-dev python3-pip python3-venv \
        mariadb-server mariadb-client curl jq \
    && rm -rf /var/lib/apt/lists/*

RUN rustup component add clippy rustfmt

# Poetry gets its own venv and is only used to export the pinned requirements.
RUN python3 -m venv /opt/poetry \
    && /opt/poetry/bin/pip install --no-cache-dir poetry poetry-plugin-export

COPY . /src
WORKDIR /src
# Image layers keep whole-second mtimes only; match that so cargo's prebuilt
# fingerprints stay fresh during the scan.
RUN find /src -exec touch -h -d "@$(date +%s)" {} +

# Python deps for py_verifier (PyFxA, tokenlib), the integration tests, the
# mock FxA server and the payload reconciler. Installed system-wide because the Python interpreter
# embedded in syncserver does not see a venv.
RUN set -eux; \
    /opt/poetry/bin/poetry export --no-interaction --with tokenserver-unit-tests \
        --without-hashes -o /tmp/requirements-root.txt; \
    (cd tools/integration_tests && /opt/poetry/bin/poetry export --no-interaction \
        --without dev --without-hashes -o /tmp/requirements-integration.txt); \
    (cd tools/tokenserver && /opt/poetry/bin/poetry export --no-interaction \
        --without dev --without-hashes -o /tmp/requirements-tokenserver.txt); \
    (cd tools/payload-reconciler && /opt/poetry/bin/poetry export --no-interaction \
        --without dev --without-hashes -o /tmp/requirements-reconciler.txt); \
    for f in root integration tokenserver reconciler; do \
        pip3 install --break-system-packages --ignore-installed --no-cache-dir \
            -r "/tmp/requirements-$f.txt"; \
    done

# Fetch every crate, then stay offline so nothing later tries the network.
RUN cargo fetch --locked
ENV CARGO_NET_OFFLINE=true

# Spanner storage with MySQL Tokenserver: the feature set production runs.
# Built with its tests, but those tests need the Spanner emulator, which is not
# in this image.
ENV SPANNER_FEATURES="--no-default-features --features=syncserver/spanner --features=py_verifier --features=syncserver/last_seen"
RUN cargo build --locked --workspace $SPANNER_FEATURES \
    && cargo test --locked --workspace $SPANNER_FEATURES --no-run

# MySQL, the default features. Built last so target/debug/syncserver is the
# MySQL server that .oss-scanner/start-services.sh runs.
RUN cargo build --locked --workspace \
    && cargo test --locked --workspace --no-run

# The scanner gives the whole build 45 minutes, so the checks in
# .oss-scanner/ci.sh are not run here. Run them in the finished image.
