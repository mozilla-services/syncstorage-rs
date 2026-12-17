#!/usr/bin/env bash
# The parts of CI that work offline in the OSS Scanner image: fmt, clippy for
# the MySQL and Spanner feature sets, the MySQL unit tests against a local
# MariaDB, and the integration tests against a local server.
set -euo pipefail
cd "$(dirname "$0")/.."
. .oss-scanner/env.sh

cargo fmt --all -- --check

# Same flags as `make clippy_mysql` and `make clippy_spanner`.
cargo clippy --locked --workspace --all-targets --no-default-features \
    --features=syncstorage-db/mysql --features=tokenserver-db/mysql --features=py_verifier \
    -- -D clippy::dbg_macro -D warnings
# shellcheck disable=SC2086
cargo clippy --locked --workspace --all-targets $SPANNER_FEATURES \
    -- -D clippy::dbg_macro -D warnings

bash .oss-scanner/start-services.sh db
cargo test --locked --workspace

# Uses a mocked GCS client, so no emulator needed.
(cd tools/payload-reconciler && python3 -m pytest .)

bash .oss-scanner/start-services.sh server
# test_e2e.py talks to the real FxA stage server, and the reconciliation tests
# need a GCS emulator; neither is reachable here.
(cd tools/integration_tests && python3 -m pytest . \
    --ignore=tokenserver/test_e2e.py \
    --ignore=test_payload_link_reconciliation.py)
