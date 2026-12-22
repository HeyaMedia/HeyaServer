# Heya server contributions

Use these rules when you change the media server.

- Follow the [documentation style](docs/STYLE.md) for README files, agent instructions, guides, and command help.
- Keep upstream provider credentials in Heya Metadata.
- Use the metadata client for shared lookups. Keep library files and user edits local.
- Check documented commands against `src/cli.rs` and the generated help.
- If the user requests a cleanup, use `REFACTOR-CLEANUP.md` when available.

## Database schema

- Implement the schema in the user-owned [TABLES.md](../TABLES.md). Ask the owner before changing any table, key, or column outside that design.
- Prepare schema migrations for review. Apply them only after the owner has reviewed and authorized the application.
- From the workspace root, run `make schema-check` against the migrated local media server database when authorized. To select a different local media server database, export `HEYA_DATABASE_URL` before invoking the target.
