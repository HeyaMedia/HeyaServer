"""Private PostgreSQL archives for Heya. Use libpq settings and a password file."""
import argparse
from datetime import datetime, timezone
import hashlib
import os
from pathlib import Path
import re
import secrets
import shutil
import stat
import subprocess
import tempfile
import time

ARCHIVE = re.compile(r"heya-\d{8}T\d{6}Z-[0-9a-f]{16}\.dump")


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def private(path, directory=False):
    info = path.lstat()
    expected = stat.S_ISDIR if directory else stat.S_ISREG
    require(expected(info.st_mode) and info.st_uid == os.getuid() and not info.st_mode & 0o077,
            "Use a private, owner-only directory and archive without links.")
    if not directory:
        require(info.st_nlink == 1, "Refusing an archive with other links.")
    return info


def postgres(*args, output=subprocess.PIPE, database=None):
    environment = {k: v for k, v in os.environ.items() if not k.startswith("HEYA_")}
    if database:
        environment["PGDATABASE"] = database
    result = subprocess.run(args, env=environment, stdin=subprocess.DEVNULL, stdout=output,
                            stderr=subprocess.DEVNULL, check=False)
    require(result.returncode == 0, f"{args[0]} failed. Check local PostgreSQL access and tool versions.")
    return result.stdout


def identity(database):
    folder = Path(__file__).resolve().parent / "tables"
    expected = hashlib.sha384(b"\n".join(
        (folder / file).read_bytes() for file in ("schema.sql", "functions.sql", "2a.sql", "2b.sql", "2c.sql", "2d.sql")
    )).hexdigest().encode("ascii")
    result = postgres("psql", "-XAtw", "-v", "ON_ERROR_STOP=1", "-c",
                      "SELECT encode(checksum, 'hex') FROM heya_server._sqlx_migrations "
                      "WHERE version = 0 AND success AND to_regnamespace('heya_transfer') IS NULL",
                      database=database)
    require(result.strip() == expected, "Unexpected database identity.")


def backup(root):
    database = os.environ.get("PGDATABASE", "")
    require(re.fullmatch(r"[A-Za-z_][A-Za-z0-9_-]*", database), "Set PGDATABASE to a database name.")
    identity(database)
    estimate = int(postgres("psql", "-XAtw", "-c", "SELECT sum(pg_total_relation_size(oid)) FROM pg_class WHERE relnamespace='heya_server'::regnamespace AND relkind='r'",
                            database=database))
    require(shutil.disk_usage(root).free > estimate + 1024**3, "Insufficient archive space.")
    stamp = datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    destination = root / f"heya-{stamp}-{secrets.token_hex(8)}.dump"
    with tempfile.NamedTemporaryFile(dir=root, suffix=".partial") as archive:
        postgres("pg_dump", "-w", "-Fc", "--schema=heya_server", "--no-owner", "--no-acl", output=archive, database=database)
        archive.flush()
        os.fsync(archive.fileno())
        postgres("pg_restore", "--list", archive.name, output=subprocess.DEVNULL)
        os.link(archive.name, destination)
    # Administration warns when the last report is older than two days.
    postgres("psql", "-Xqw", "-v", "ON_ERROR_STOP=1", "-c", "INSERT INTO heya_server.task_runs(record_type,finished_at) VALUES ('backup',now())",
             database=database)
    print(destination.name)


def restore(root, name):
    require(ARCHIVE.fullmatch(name), "Specify a Heya archive filename.")
    archive = root / name
    private(archive)
    postgres("pg_restore", "--list", str(archive), output=subprocess.DEVNULL)
    # Never accept a destination from the user or a database name from the dump.
    destination = "heya_restore_" + secrets.token_hex(12)
    postgres("createdb", "-w", "--maintenance-db=postgres", "--template=template0", destination,
             database="postgres")
    print(f"Created {destination}. Keep it isolated until review.", flush=True)
    # Schema-only selection excludes extensions. Install them before the
    # indexes that reference their operator classes.
    postgres("psql", "-Xqw", "-v", "ON_ERROR_STOP=1", "-c",
             "CREATE EXTENSION IF NOT EXISTS pg_trgm WITH SCHEMA public; "
             "DO $$ BEGIN IF EXISTS(SELECT FROM pg_available_extensions WHERE name='vector') "
             "THEN CREATE EXTENSION IF NOT EXISTS vector WITH SCHEMA public; END IF; END $$;",
             database=destination)
    postgres("pg_restore", "-w", "--single-transaction", "--no-owner", "--no-acl",
             "--dbname", destination, str(archive), database=destination)
    identity(destination)
    print("Restored. No service configuration changed.")


def prune(root, days, apply):
    require(days >= 1, "Keep at least one full day.")
    cutoff = time.time() - days * 86400
    archives = sorted((private(p).st_mtime, p) for p in root.iterdir() if ARCHIVE.fullmatch(p.name))
    for modified, path in archives[:-2]:
        if modified < cutoff:
            if apply:
                path.unlink()
            print("Removed" if apply else "Would remove", path.name)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="Existing private archive directory outside the checkout")
    commands = parser.add_subparsers(dest="action", required=True)
    commands.add_parser("backup")
    commands.add_parser("restore-new").add_argument("archive")
    retain = commands.add_parser("prune")
    retain.add_argument("--days", type=int, default=30)
    retain.add_argument("--apply", action="store_true", help="Delete listed archives except the newest two")
    args = parser.parse_args()
    require(os.name == "posix", "Use a POSIX host with owner-only permissions.")
    os.umask(0o077)
    root = args.directory.absolute()
    private(root, directory=True)
    require(not root.resolve().is_relative_to(Path(__file__).resolve().parents[1]),
            "Store archives outside the server checkout.")
    if args.action != "prune":
        require(all(os.environ.get(key) for key in ("PGHOST", "PGPORT", "PGUSER")),
                "Set PGHOST, PGPORT and PGUSER explicitly.")
        require(not os.environ.get("PGSERVICE") and not os.environ.get("PGHOSTADDR"),
                "Clear conflicting libpq service or host overrides.")
        require("," not in os.environ["PGHOST"], "Choose one PostgreSQL host.")
    if args.action == "backup":
        backup(root)
    elif args.action == "restore-new":
        restore(root, args.archive)
    else:
        prune(root, args.days, args.apply)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError):
        raise SystemExit("Database operation failed. Check private storage and PostgreSQL tools.") from None
