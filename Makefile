# Standalone checkout. The parent workspace keeps its own watcher and database.
.PHONY: backend cli setup ready db image
backend:
	@cargo run --locked -p heya -- serve --worker --cron
cli:
	@cargo run --locked -p heya -- $(ARGS)
setup:
	@cargo run --locked -p heya -- setup
ready:
	@cargo run --locked -p heya -- ready --worker --cron
db:
	@docker compose -f compose.yaml up -d --wait db
image:
	@docker buildx build --platform linux/amd64 --load -t heya-server:local .
