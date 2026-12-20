# Heya server contributions

Use these rules when you change the media server.

- Follow the [documentation style](docs/STYLE.md) for README files, agent instructions, guides, and command help.
- Keep upstream provider credentials in Heya Metadata.
- Use the metadata client for shared lookups. Keep library files and user edits local.
- Check documented commands against `src/cli.rs` and the generated help.
- If the user requests a cleanup, use `REFACTOR-CLEANUP.md` when available.
