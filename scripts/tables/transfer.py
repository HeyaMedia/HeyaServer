"""Rehearse the 0217 storage change on a static, isolated Docker restore.

Run python3 transfer.py CONTAINER. Repeat the command to resume. The database
must be named rehearsal. Restore the 0217 dump into public, excluding the two
sonic HNSW indexes if desired. Keep all clients and writers out of this copy.
Python 3.10+ and Docker suffice. No host database connection is accepted.

For a serial rehearsal, run with no flags. To overlap work, start with
--defer-vectors. When copy_sonic_analysis finishes, use --vectors-only
in another terminal. When both commands finish, run without flags to
build the remaining sonic keys, check references and confirm completion.
Keep a minimum of 35 GiB free on the host. Use a separate disk monitor.

"""

import argparse
import hashlib
import json
import re
import subprocess
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent


def sql(text):
    result = subprocess.run(
        [
            "docker",
            "exec",
            "-i",
            container,
            "psql",
            "-XqAt",
            "-U",
            "postgres",
            "-d",
            "rehearsal",
            "-v",
            "ON_ERROR_STOP=1",
            "-v",
            "VERBOSITY=terse",
        ],
        input="SET search_path = heya_next, public; SET lock_timeout='30s'; \n" + text,
        text=True,
        capture_output=True,
    )
    if result.returncode:
        # Never print a failing row or SQL containing a private value.
        raise SystemExit(
            "Stopped at the last printed part. Check the isolated database privately."
        )
    return result.stdout.strip()


def parts(filename):
    chunks = re.split(r"^-- part (\w+)\n", (HERE / filename).read_text(), flags=re.M)
    return dict(zip(chunks[1::2], chunks[2::2], strict=True))


def run(label, body):
    assert re.fullmatch(r"[a-z0-9_]+", label)
    token = hashlib.sha256(body.encode()).hexdigest()
    if label in done:
        if done[label] != token:
            raise SystemExit(f"{label} changed. Use a fresh restore.")
        return
    print(f"Starting {label}", flush=True)
    start = time.monotonic()
    sql(f"""
        BEGIN;
        SELECT pg_advisory_xact_lock(217, {2 if label == "vectors" else 1});
        {"SET LOCAL maintenance_work_mem='1750MB'; SET LOCAL max_parallel_maintenance_workers=0;" if label == "vectors" else ""}
        INSERT INTO rehearsal_log.parts VALUES ('{label}', '{token}', clock_timestamp(), NULL);
        {body}
        UPDATE rehearsal_log.parts SET finished_at = clock_timestamp() WHERE name = '{label}';
        COMMIT;
    """)
    print(f"Finished {label} in {time.monotonic() - start:.2f} s", flush=True)


def check_source():
    expected = {
        int(path.name.split("_")[0]): hashlib.sha384(path.read_bytes()).hexdigest()
        for path in (HERE.parents[1] / "migrations").glob("[0-9]*.sql")
        if int(path.name.split("_")[0]) <= 217
    }
    installed = sql(
        "SELECT version, encode(checksum, 'hex') FROM public._sqlx_migrations WHERE success;"
    )
    actual = {int(v): h for v, h in (r.split("|") for r in installed.splitlines())}
    if len(expected) != 207 or actual != expected:
        raise SystemExit("The migration history differs from 0217.")
    if (
        sql("""
        SELECT count(*) = 191 AND
            NOT EXISTS (SELECT FROM public._sqlx_migrations WHERE NOT success) AND
            NOT EXISTS (SELECT FROM public.playlist_links) AND
            EXISTS (SELECT FROM public.file_steps_fill WHERE done_at IS NOT NULL)
        FROM pg_tables WHERE schemaname = 'public';
    """)
        != "t"
    ):
        raise SystemExit(
            "Check source tables, old playlist links and the file step cursor."
        )


def sequences():
    result = []
    for destination, owner, tables in (
        (
            "work_source_id",
            "work",
            "album_labels_due album_plays_due music_collections_due music_credit_names music_names_due title_streams_due",
        ),
        (
            "library_deltas_source_id",
            "library_deltas",
            "library_counts library_sizes genre_counts letter_counts",
        ),
        ("room_messages_id_seq", "room_messages", "room_messages"),
    ):
        # Never reuse a number consumed by a transaction that rolled back.
        sources = [
            f"SELECT last_value + is_called::int AS n FROM public.{s}_id_seq"
            for s in tables.split()
        ]
        # Rows that had no old number can consume the new default during load.
        sources.extend(
            [
                f"SELECT last_value + is_called::int FROM heya_next.{destination}",
                f"SELECT max(id) + 1 FROM heya_next.{owner}",
            ]
        )
        result.append(
            f"SELECT setval('heya_next.{destination}', max(n), false) FROM ("
            + " UNION ALL ".join(sources)
            + ") used;"
        )
    return "\n".join(result)


def compare(name):
    # record_send includes type OIDs, NULL markers and lengths. Use two
    # commutative aggregates to preserve multiplicity without a full sort.
    def digest(schema):
        return f"""
            SELECT count(*) AS n, sum(h) AS total, bit_xor(h) AS parity
            FROM (SELECT hashtextextended(md5(record_send(t)), 217) AS h
                  FROM {schema}.{name} t OFFSET 0) rows
        """

    return f"""
        INSERT INTO rehearsal_log.results
        SELECT '{name}', a.n, b.n, a.total, b.total, a.parity, b.parity
        FROM ({digest("public")}) a CROSS JOIN ({digest("check_0217")}) b;
    """


def main():
    check_source()
    sql("""
        CREATE SCHEMA IF NOT EXISTS rehearsal_log;
        CREATE TABLE IF NOT EXISTS rehearsal_log.parts (
            name text PRIMARY KEY, digest text NOT NULL,
            started_at timestamptz NOT NULL, finished_at timestamptz
        );
        CREATE TABLE IF NOT EXISTS rehearsal_log.results (
            name text PRIMARY KEY, before_rows bigint, after_rows bigint,
            before_sum numeric, after_sum numeric, before_xor bigint, after_xor bigint,
            CHECK (before_rows = after_rows AND before_sum IS NOT DISTINCT FROM after_sum
                AND before_xor IS NOT DISTINCT FROM after_xor)
        );
    """)
    done.update(
        row.split("|")
        for row in sql("SELECT name,digest FROM rehearsal_log.parts").splitlines()
    )
    schema = parts("schema.sql")
    data = parts("copy.sql")
    if options.vectors_only and "copy_sonic_analysis" not in done:
        raise SystemExit("Finish the sound measurement copy first.")
    run("tables", schema["tables"])
    run("copy_sonic_analysis", data.pop("sonic_analysis"))
    if options.vectors_only:
        run("vectors", schema["vectors"])
        return
    for name, body in data.items():
        run("copy_" + name, body)
    run("sequences", sequences())
    for group in ("keys", "references"):
        # A failed index build need only repeat work on that one table.
        by_table = {}
        for statement in schema[group].strip().split(";\n"):
            statement = statement.rstrip(";")
            table = re.search(r"(?:ALTER TABLE| ON ) ?(\w+)", statement)[1]
            by_table.setdefault(table, []).append(statement + ";")
        for table in sorted(by_table, key=lambda t: t == "sonic_analysis"):
            if table == "sonic_analysis" and options.defer_vectors:
                continue
            run(group + "_" + table, "\n".join(by_table[table]))
    if options.load_only:
        return
    run("readers", schema["readers"])
    run("projections", (HERE / "compare.sql").read_text())
    names = sql(
        "SELECT viewname FROM pg_views WHERE schemaname='check_0217' ORDER BY 1"
    ).splitlines()
    if (
        set(names)
        != set(
            sql("""
        SELECT tablename FROM pg_tables WHERE schemaname = 'public'
          AND tablename NOT LIKE 'river_%' AND tablename <> 'playlist_links'
    """).splitlines()
        )
        or len(names) != 185
    ):
        raise SystemExit("Missing comparison views.")
    for name in sorted(
        names, key=lambda n: n not in ("library_files_details", "sonic_analysis")
    ):
        run("check_" + name, compare(name))
    if options.defer_vectors:
        print(
            "Finish the vector build and rerun without flags to validate the remaining keys."
        )
        return
    run("vectors", schema["vectors"])
    for table in sql(
        "SELECT tablename FROM pg_tables WHERE schemaname='heya_next' ORDER BY 1"
    ).splitlines():
        if not re.fullmatch(r"[a-z0-9_]+", table):
            raise SystemExit("Unexpected table name.")
        if "analyze_" + table not in done:
            # VACUUM cannot run inside a transaction. It can safely repeat.
            sql("VACUUM heya_next." + table + ";")
        run("analyze_" + table, "ANALYZE heya_next." + table + ";")
    if (
        sql("""
        SELECT NOT EXISTS (SELECT FROM pg_index i JOIN pg_class c ON c.oid=i.indrelid
             WHERE c.relnamespace='heya_next'::regnamespace AND NOT i.indisvalid)
           AND NOT EXISTS (SELECT FROM pg_constraint WHERE connamespace='heya_next'::regnamespace AND NOT convalidated)
           AND NOT EXISTS (SELECT FROM pg_constraint WHERE connamespace='heya_next'::regnamespace
                AND contype='f' AND confrelid::regclass::oid NOT IN
                    (SELECT oid FROM pg_class WHERE relnamespace='heya_next'::regnamespace))
           AND (SELECT last_value + is_called::int FROM heya_next.work_source_id)
               > (SELECT coalesce(max(id), 0) FROM heya_next.work)
           AND (SELECT last_value + is_called::int FROM heya_next.work_ticket_seq)
               > (SELECT coalesce(max(ticket), 0) FROM heya_next.work)
           AND (SELECT last_value + is_called::int FROM heya_next.library_deltas_source_id)
               > (SELECT coalesce(max(id), 0) FROM heya_next.library_deltas)
           AND (SELECT last_value + is_called::int FROM heya_next.room_messages_id_seq)
               > (SELECT coalesce(max(id), 0) FROM heya_next.room_messages)
           AND (SELECT count(*)=185 FROM rehearsal_log.results)
           AND (SELECT count(*)=135 FROM pg_tables WHERE schemaname='heya_next')
           AND (SELECT count(*)=184 FROM pg_constraint WHERE connamespace='heya_next'::regnamespace AND contype='f')
           AND (SELECT count(*)=491 + 2 * (EXISTS (SELECT FROM pg_extension WHERE extname='vector'))::int
                FROM pg_indexes WHERE schemaname='heya_next');
    """)
        != "t"
    ):
        raise SystemExit("Invalid constraint, reference, index or count.")
    print(
        "Checked 185 projections. Legacy playlist_links is empty. River stays in public."
    )
    print(
        sql("""
        SELECT split_part(name, '_', 1), count(*),
               round(sum(extract(epoch FROM finished_at - started_at)), 2) AS seconds
        FROM rehearsal_log.parts GROUP BY 1 ORDER BY 1;
        SELECT 'matched rows', sum(before_rows) FROM rehearsal_log.results;
        SELECT 'target bytes', sum(pg_total_relation_size(oid)) FROM pg_class
        WHERE relnamespace='heya_next'::regnamespace AND relkind='r';
    """)
    )


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("container")
    parser.add_argument(
        "--load-only", action="store_true", help="stop before readers and comparisons"
    )
    parser.add_argument(
        "--vectors-only", action="store_true", help="build distance indexes separately"
    )
    parser.add_argument(
        "--defer-vectors",
        action="store_true",
        help="postpone sonic indexes, references and final checks",
    )
    options = parser.parse_args()
    if options.vectors_only and (options.load_only or options.defer_vectors):
        parser.error("--vectors-only must run separately")
    info = json.loads(
        subprocess.check_output(["docker", "container", "inspect", options.container])
    )[0]
    if info["HostConfig"]["NetworkMode"] != "none" or not info["HostConfig"]["Memory"]:
        raise SystemExit("Use an isolated, memory-limited container.")
    container = info["Id"]
    done = {}
    main()
