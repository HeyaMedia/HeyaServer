# Standalone checkout. The parent workspace keeps its own watcher and database.
ifneq ($(wildcard ../dev/watch.rs),)
export CARGO_TARGET_DIR ?= $(abspath ../target)
endif

.PHONY: help backend backend-once backend-check check cleanup cli setup ready db image fmt hooks acceptance database-test

LIBRARIES := heya-admin heya-analysis heya-assistant heya-base heya-browse heya-compat heya-engine heya-imports heya-personal heya-play heya-server-media heya-server-names heya-library heya-matching
LIBRARY_TARGETS := $(addprefix -p ,$(LIBRARIES))

help:
	@echo "make backend        Run Heya server, worker and scheduler"
	@echo "make backend-once   Run Heya once without a watcher"
	@echo "make backend-check  Check formatting, Clippy and unit tests"
	@echo "make cleanup        Prune stale build caches (from the Heya workspace)"
	@echo "make cli ARGS=...   Run one heya command"
	@echo "make setup          Create the first administrator"
	@echo "make db             Start local PostgreSQL in Docker"
	@echo "make fmt            Format the Rust code"

backend backend-once:
	@cargo run --locked -p heya -- serve --worker --cron

backend-check check:
	@cargo fmt --all --check
	@cargo clippy --locked -p heya $(LIBRARY_TARGETS) --all-targets -- -D warnings
	@cargo test --locked -p heya $(LIBRARY_TARGETS) --bin heya --lib

cleanup:
	@if [ -f ../dev/cleanup.rs ]; then \
		$(MAKE) --no-print-directory -C .. cleanup DRY_RUN="$(DRY_RUN)" ARGS="$(or $(ARGS),backend)"; \
	else \
		echo "Workspace cleanup is only available inside the Heya workspace." >&2; \
	fi

cli:
	@cargo run --locked -p heya -- $(ARGS)
setup:
	@cargo run --locked -p heya -- setup
ready:
	@cargo run --locked -p heya -- ready --worker --cron
db:
	@docker compose -f compose.dev.yaml up -d --wait db
image:
	@docker buildx build --platform linux/amd64 --load -t heya-server:local .

hooks:
	@./scripts/setup-hooks

fmt:
	@cargo fmt --all

acceptance:
	@cargo test --locked -p heya --test service -- --ignored --test-threads=1 \
		--skip hardware:: --skip inventory_scale:: --skip share:: --skip ranked_music_scale --skip real_sonic_models --skip real_beats \
		--skip admin:: --skip playback:: --skip library:: --skip scanner:: --skip artwork:: \
		--skip profile:: --skip browse:: --skip hierarchy::

database-test:
	@cargo test --locked -p heya-engine --lib -- --ignored --test-threads=1 \
		scan_keeps_its_place_and_marks_nothing_on_its_own
