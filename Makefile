# Standalone checkout. The parent workspace keeps its own watcher and database.
.PHONY: backend cli setup ready db image fmt hooks acceptance database-test
backend:
	@cargo run --locked -p heya -- serve --worker --cron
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
	@cargo test --locked -p heya --bin heya -- --ignored --test-threads=1 \
		scan_keeps_its_place_and_marks_nothing_on_its_own
