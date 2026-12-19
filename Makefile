# These shortcuts use the local Compose services. For deployments run the
# binary directly with HEYA_METADATA_DATABASE_URL set by the secret manager.
# Give the standalone preview its own lock even when V3 runs on the same host.
HEYA_METADATA_IMAGE_CACHE_DIR ?= $(or $(XDG_CACHE_HOME),$(HOME)/.cache)/heya-metadata-dev
HEYA_METADATA_CATALOG_STORAGE ?= clickhouse
override LOCAL = HEYA_METADATA_CATALOG_STORAGE="$(HEYA_METADATA_CATALOG_STORAGE)" HEYA_METADATA_MUSICBRAINZ_READ=true HEYA_METADATA_MUSICBRAINZ_STORAGE=clickhouse HEYA_METADATA_IMAGE_CACHE_DIR="$(HEYA_METADATA_IMAGE_CACHE_DIR)" \
	HEYA_METADATA_DATABASE_URL=postgres://heya:local-dev-only@127.0.0.1:5471/heya_metadata \
	HEYA_METADATA_CLICKHOUSE_URL=http://127.0.0.1:58124 \
	HEYA_METADATA_CLICKHOUSE_DATABASE=heya_metadata HEYA_METADATA_CLICKHOUSE_USER=heya \
	HEYA_METADATA_CLICKHOUSE_PASSWORD="$$(cat .env.clickhouse-password)"
override TARGET = $(shell cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
override METADATA = $(LOCAL) "$(TARGET)/debug/heya-metadata"

.PHONY: hooks secrets audit
.PHONY: help build setup dev worker cron all-in-one meta seed check acceptance columnar workload scale down
help:
	@echo "make hooks            Enable repository hooks in this clone"
	@echo "make secrets          Scan tracked content and Git history"
	@echo "make audit            Check dependencies against RustSec"
	@echo "make build            Build the server, API types and Rust client"
	@echo "make setup            Start local PostgreSQL and ClickHouse and initialize storage"
	@echo "make dev              Run the local catalogue and scheduler with reload"
	@echo "make worker           Run the provider worker with reload"
	@echo "make cron             Run a separate scheduler"
	@echo "make all-in-one       Run the local catalogue, scheduler and worker"
	@echo "make meta ARGS=...    Run a local metadata command"
	@echo "make seed             Request showcase titles from live providers"
	@echo "make check            Check formatting, lint and run Rust tests"
	@echo "make acceptance       Run service tests in disposable PostgreSQL"
	@echo "make columnar         Test ClickHouse storage with disposable databases"
	@echo "make workload         Exercise worker limits and recovery"
	@echo "make scale            Check catalogue queries with 200,000 records"
	@echo "make down             Stop local stores while retaining their data"

build:
	@cargo build --locked --workspace

.env.clickhouse-password:
	@python3 -c "import os,secrets; os.umask(0o077); open('$@','x').write(secrets.token_hex(32))"

setup: build .env.clickhouse-password
	@docker compose up -d --wait
	@$(METADATA) migrate
	@$(METADATA) archive enable

dev worker: .env.clickhouse-password
	@$(LOCAL) python3 -u dev.py $(if $(filter worker,$@),--worker)

cron: build .env.clickhouse-password
	@$(METADATA) cron

all-in-one: build .env.clickhouse-password
	@$(METADATA) serve --worker --cron

meta: build .env.clickhouse-password
	@$(METADATA) $(ARGS)

seed: build .env.clickhouse-password
	@$(METADATA) catalog seed seeds/showcase.json

hooks:
	@command -v gitleaks >/dev/null || { echo "Install Gitleaks v8 first."; exit 1; }
	@cargo audit --version >/dev/null
	@git config --local core.hooksPath .githooks
	@echo "Enabled .githooks for this repository"

secrets:
	@.githooks/pre-commit
	@gitleaks git --log-opts="--all --full-history -m" --no-banner --redact .

audit:
	@cargo audit

check:
	@cargo fmt --all --check
	@cargo clippy --locked --workspace --all-targets -- -D warnings
	@cargo test --locked --workspace

SUITES := acceptance catalog optional languages availability album_tracks flows readiness \
          coverage api_contract linked enrichment recommendations musicbrainz scheduler previews

acceptance: build
	@set -e; for suite in $(SUITES); do python3 -u tests/$$suite.py; done

columnar workload scale: build
	@python3 -u tests/$@.py

down:
	@docker compose down
