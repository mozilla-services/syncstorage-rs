#!/usr/bin/env bash
# Start what a local syncserver needs, with no network access.
#
#   bash .oss-scanner/start-services.sh db       MariaDB with the test databases
#   bash .oss-scanner/start-services.sh server   that, plus the mock FxA server on
#                                                :6000 and syncserver (MySQL build,
#                                                Tokenserver on) on :8000
#
# Safe to run more than once. Logs go to /tmp/mariadb.log, /tmp/mock-fxa.log
# and /tmp/syncserver.log.
set -euo pipefail
cd "$(dirname "$0")/.."
. .oss-scanner/env.sh

mode="${1:-db}"

wait_for() {
    local what="$1"; shift
    for _ in $(seq 1 60); do
        if "$@" >/dev/null 2>&1; then
            return 0
        fi
        sleep 1
    done
    echo "$what did not come up" >&2
    return 1
}

if ! mariadb-admin ping --silent >/dev/null 2>&1; then
    mkdir -p /run/mysqld
    chown mysql:mysql /run/mysqld
    mariadbd --user=mysql --bind-address=127.0.0.1 >/tmp/mariadb.log 2>&1 &
    wait_for MariaDB mariadb-admin ping --silent
fi

mariadb -u root <<'SQL'
CREATE DATABASE IF NOT EXISTS syncstorage_rs;
CREATE DATABASE IF NOT EXISTS tokenserver_rs;
CREATE USER IF NOT EXISTS 'sample_user'@'localhost' IDENTIFIED BY 'sample_password';
CREATE USER IF NOT EXISTS 'sample_user'@'127.0.0.1' IDENTIFIED BY 'sample_password';
GRANT ALL ON syncstorage_rs.* TO 'sample_user'@'localhost';
GRANT ALL ON tokenserver_rs.* TO 'sample_user'@'localhost';
GRANT ALL ON syncstorage_rs.* TO 'sample_user'@'127.0.0.1';
GRANT ALL ON tokenserver_rs.* TO 'sample_user'@'127.0.0.1';
FLUSH PRIVILEGES;
SQL

if [ "$mode" != "server" ]; then
    exit 0
fi

if ! curl -fs "http://localhost:${MOCK_FXA_SERVER_PORT}/v1/jwks" >/dev/null 2>&1; then
    python3 tools/integration_tests/tokenserver/mock_fxa_server.py >/tmp/mock-fxa.log 2>&1 &
    wait_for "mock FxA server" curl -fs "http://localhost:${MOCK_FXA_SERVER_PORT}/v1/jwks"
fi

if ! curl -fs "http://localhost:${SYNC_PORT}/__heartbeat__" >/dev/null 2>&1; then
    ./target/debug/syncserver >/tmp/syncserver.log 2>&1 &
    wait_for syncserver curl -fs "http://localhost:${SYNC_PORT}/__heartbeat__"
fi
