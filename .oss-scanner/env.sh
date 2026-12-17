# Environment for running syncserver, its unit tests and the integration tests
# inside the OSS Scanner image. Source it: `. .oss-scanner/env.sh`.
# These are test values only, the same ones the Makefile and CI use.

_repo="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

export SYNC_HOST=127.0.0.1
export SYNC_PORT=8000
export SYNC_MASTER_SECRET=secret0
export SYNC_SYNCSTORAGE__DATABASE_URL=mysql://sample_user:sample_password@localhost/syncstorage_rs
export SYNC_TOKENSERVER__DATABASE_URL=mysql://sample_user:sample_password@localhost/tokenserver_rs
export SYNC_TOKENSERVER__ENABLED=true
export SYNC_TOKENSERVER__NODE_TYPE=mysql
export SYNC_TOKENSERVER__RUN_MIGRATIONS=true
export SYNC_TOKENSERVER__FXA_EMAIL_DOMAIN=api-accounts.stage.mozaws.net
export SYNC_TOKENSERVER__FXA_METRICS_HASH_SECRET=secret0
export SYNC_TOKENSERVER__FXA_OAUTH_SERVER_URL=http://localhost:6000

export MOCK_FXA_SERVER_HOST=127.0.0.1
export MOCK_FXA_SERVER_PORT=6000

export SYNC_SERVER_URL=http://localhost:8000
export TOKENSERVER_HOST=http://localhost:8000
export PYTHONPATH="$_repo:$_repo/tools"
export SQLALCHEMY_SILENCE_UBER_WARNING=1

# The unit tests share one database.
export RUST_TEST_THREADS=1

unset _repo
