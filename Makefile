# These shortcuts use the local Compose services. For deployments run the
# binary directly with HEYA_METADATA_DATABASE_URL set by the secret manager.
# Give the standalone checkout its own data, and so its own preview lock, even
# when V3 runs on the same host.
HEYA_METADATA_DATA_DIR ?= $(CURDIR)/.data
HEYA_METADATA_CATALOG_STORAGE ?= clickhouse
override LOCAL = HEYA_METADATA_CATALOG_STORAGE="$(HEYA_METADATA_CATALOG_STORAGE)" HEYA_METADATA_MUSICBRAINZ_READ=true HEYA_METADATA_MUSICBRAINZ_STORAGE=clickhouse HEYA_METADATA_DATA_DIR="$(HEYA_METADATA_DATA_DIR)" \
	HEYA_METADATA_DATABASE_URL=postgres://heya:local-dev-only@127.0.0.1:5471/heya_metadata \
	HEYA_METADATA_CLICKHOUSE_URL=http://127.0.0.1:58124 \
	HEYA_METADATA_CLICKHOUSE_DATABASE=heya_metadata HEYA_METADATA_CLICKHOUSE_USER=heya \
	HEYA_METADATA_CLICKHOUSE_PASSWORD="$$(cat .env.clickhouse-password)"
override TARGET = $(shell cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')
override METADATA = $(LOCAL) "$(TARGET)/debug/heya-metadata"

.PHONY: hooks secrets audit fmt
.PHONY: help build setup dev worker cron all-in-one meta seed check acceptance columnar workload scale down
help:
	@echo "make hooks            Enable repository hooks in this clone"
	@echo "make fmt              Format the Rust workspace"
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

# The launcher shares the combined target when this checkout is inside Heya.
DEV_TARGET := $(if $(and $(wildcard ../backend/Cargo.toml),$(wildcard ../.cargo/config.toml)),$(abspath ../target),$(CURDIR)/target)

dev worker: .env.clickhouse-password
	@$(LOCAL) sh scripts/dev "$(CURDIR)/Cargo.toml" "$(DEV_TARGET)" $(if $(filter worker,$@),--worker)

cron: build .env.clickhouse-password
	@$(METADATA) cron

all-in-one: build .env.clickhouse-password
	@$(METADATA) serve --worker --cron

meta: build .env.clickhouse-password
	@$(METADATA) $(ARGS)

seed: build .env.clickhouse-password
	@$(METADATA) catalog seed seeds/showcase.json

fmt:
	@cargo fmt --all

hooks:
	@command -v gitleaks >/dev/null || { echo "Install Gitleaks v8 first."; exit 1; }
	@cargo audit --version >/dev/null
	@cargo fmt --version >/dev/null
	@command -v timeout >/dev/null || command -v gtimeout >/dev/null || { echo "Install timeout or GNU coreutils first."; exit 1; }
	@test -x .githooks/pre-commit && test -x .githooks/pre-push && test -x scripts/check-tree || \
		{ echo 'Make .githooks/pre-commit, .githooks/pre-push and scripts/check-tree executable first.' >&2; exit 1; }
	@set -e; hooks_path=$$(git config --get core.hooksPath || true); \
		case "$$hooks_path" in \
			.githooks|"$(CURDIR)/.githooks") ;; \
			'') default_hooks=$$(git rev-parse --git-path hooks); \
				if [ -d "$$default_hooks" ]; then \
					custom_hooks=$$(find "$$default_hooks" -maxdepth 1 \( -type f -o -type l \) ! -name '*.sample' -print); \
					if [ -n "$$custom_hooks" ]; then \
						printf 'Move or chain the existing Git hooks before running make hooks:\n%s\n' "$$custom_hooks" >&2; \
						exit 1; \
					fi; \
				fi; \
				git config --local core.hooksPath .githooks ;; \
			*) printf 'Existing core.hooksPath is %s. Chain the repository hooks from that directory.\n' "$$hooks_path" >&2; exit 1 ;; \
		esac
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

acceptance: build
	@cargo test --locked -p heya-metadata --test service -- --ignored --test-threads=1 --skip columnar:: --skip exchange:: --skip opt_in:: --skip scale:: --skip workload::
	@python3 -u tests/musicbrainz.py

columnar: build
	@cargo test --locked -p heya-metadata --test service columnar:: -- --ignored --test-threads=1
	@python3 -u tests/columnar.py

.PHONY: idle
idle:
	@cargo test --locked -p heya-metadata --test service opt_in::idle_activity -- --ignored --nocapture

scale:
	@cargo test --locked -p heya-metadata --test service scale::browse_query_scale -- --ignored --nocapture

workload:
	@cargo test --locked -p heya-metadata --test service workload:: -- --ignored --nocapture

down:
	@docker compose down
