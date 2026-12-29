#!/usr/bin/env python3
"""Check both sides of a stopped transfer with libpq settings and psql.

Run python3 scripts/tables/catalog.py on the rehearsal after transfer. Only
catalog metadata is read. The verification views live in a rolled-back
transaction. No table data or connection strings appear in the report.
"""
import json
import re
import subprocess
import sys
from collections import defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
DISTANCE = ('sonic_analysis_neighbors', 'sonic_analysis_sound')
CATALOG = """
WITH rel AS (
    SELECT oid, CASE relnamespace WHEN pg_my_temp_schema() THEN 'mapped'
                ELSE relnamespace::regnamespace::text END AS n,
           CASE relnamespace WHEN pg_my_temp_schema() THEN substr(relname,8)
                ELSE relname::text END AS t
    FROM pg_class WHERE (relnamespace IN ('public'::regnamespace, 'heya_server'::regnamespace)
        AND relkind IN ('r','p')) OR (relnamespace=pg_my_temp_schema() AND relkind='v')
)
SELECT json_build_object(
 'columns', (SELECT json_agg(json_build_array(n,t,a.attname,format_type(a.atttypid,a.atttypmod),
    a.attcollation::regcollation::text, a.attnotnull, a.attidentity, a.attgenerated,
    pg_get_expr(d.adbin,d.adrelid)))
   FROM rel JOIN pg_attribute a ON a.attrelid=rel.oid
   LEFT JOIN pg_attrdef d ON d.adrelid=rel.oid AND d.adnum=a.attnum
   WHERE a.attnum>0 AND NOT a.attisdropped),
 'checks', (SELECT json_agg(json_build_array(n,t,c.conname,pg_get_expr(c.conbin,c.conrelid),c.convalidated))
   FROM rel JOIN pg_constraint c ON c.conrelid=rel.oid WHERE c.contype='c'),
 'indexes', (SELECT json_agg(json_build_array(n,t,idx.relname,am.amname,i.indisunique,
    i.indnullsnotdistinct, i.indisvalid, pg_get_expr(i.indpred,i.indrelid),
    (SELECT json_agg(json_build_array(pg_get_indexdef(i.indexrelid,k+1,false),
         i.indcollation[k]::regcollation::text,op.opcname,
         (i.indoption[k]&1)<>0,(i.indoption[k]&2)<>0,k>=i.indnkeyatts) ORDER BY k)
     FROM generate_series(0,i.indnatts-1) k LEFT JOIN pg_opclass op ON op.oid=i.indclass[k])))
   FROM (SELECT * FROM rel
         UNION ALL SELECT to_regclass('pg_temp.old_audio'), 'old_audio', 'sonic_analysis'
         UNION ALL SELECT to_regclass('pg_temp.new_audio'), 'new_audio', 'sonic_analysis'
   ) src JOIN pg_index i ON i.indrelid=src.oid JOIN pg_class idx ON idx.oid=i.indexrelid
   JOIN pg_am am ON am.oid=idx.relam)
);
ROLLBACK;
"""


def distance_sql():
    """Rehearsals omit both large indexes. Let PostgreSQL compare the original
    definitions from migration 11 and the sound worker with the new layout
    on empty tables when pgvector is available.
    """
    layout = (HERE / 'schema.sql').read_text()
    commands = [
        "CREATE TEMP TABLE old_audio (LIKE public.sonic_analysis)",
        "CREATE TEMP TABLE new_audio (LIKE heya_server.sonic_analysis)",
        "CREATE INDEX old_sonic_analysis_neighbors ON old_audio USING hnsw "
        "((embedding::halfvec(1280)) halfvec_cosine_ops) "
        "WHERE embedding IS NOT NULL AND cardinality(embedding)=1280",
        "CREATE INDEX old_sonic_analysis_sound ON old_audio USING hnsw "
        "((clap_embedding::halfvec(512)) halfvec_cosine_ops) WHERE clap_embedding IS NOT NULL",
    ]
    for name in DISTANCE:
        definition = re.search(rf'CREATE INDEX {name} ON sonic_analysis (.*?);', layout, re.S)
        if not definition:
            raise SystemExit(f'Missing index in schema.sql: {name}')
        commands.append(f'CREATE INDEX new_{name} ON new_audio {definition[1]}')
    return ("DO $$ BEGIN IF to_regtype('public.halfvec') IS NOT NULL THEN\n"
            + ";\n".join(commands) + ";\nEND IF; END $$;\n")


def catalog(mapping):
    views = mapping.replace("CREATE SCHEMA check_0217;", "").replace(
        "CREATE VIEW check_0217.", "CREATE TEMP VIEW verify_")
    sql = "BEGIN; SET LOCAL search_path=pg_catalog,public,heya_server;\n"
    sql += views + distance_sql() + CATALOG
    result = subprocess.run(["psql", "-XAtqw", "-v", "ON_ERROR_STOP=1"], input=sql,
                            text=True, capture_output=True)
    if result.returncode:
        raise SystemExit("Cannot read both catalogs. Check the completed transfer and libpq settings.")
    return json.loads(result.stdout)


def mappings(text):
    """The few joins use file_steps for the analysis version and time."""
    tables, columns, scopes = {}, {}, {}
    for src, projection, target, tail in re.findall(
            r'CREATE VIEW check_0217\.(\w+) AS\s+SELECT (.*?)\s+FROM heya_server\.(\w+)(.*?);',
            text, re.S):
        tables[src] = target
        where = re.search(r'\bWHERE (.*)$', tail) if 'UNION ALL' not in tail else None
        scopes[src] = where[1] if where else ''
        for item in projection.split(','):
            m = re.fullmatch(r'(?:(\w+)\.)?"?(\w+)"?(?:::smallint)?(?: AS "?(\w+)"?)?', item.strip())
            if not m:
                raise ValueError(f"Unmapped expression in {src}")
            alias, col, name = m.groups()
            columns[src, name or col] = ('file_steps' if alias == 'a' else target, col)
    if len(tables) != text.count("CREATE VIEW"):
        raise ValueError("A view in compare.sql has no table mapping")
    # River creates these itself. They are compared separately during transfer.
    for relation in ('river_job', 'river_leader', 'river_queue', 'river_notification', 'river_migration'):
        tables[relation] = relation
        scopes[relation] = ''
    return tables, columns, scopes


def normalize(expr):
    if not expr:
        return ''
    expr = re.sub(r'\b(?:heya_server|public)\.', '', expr)
    expr = re.sub(r"('(?:''|[^'])*')::text\b(?!\[)", r"\1", expr)
    expr = re.sub(r'"([a-z_]\w*)"', r'\1', expr)
    return ' '.join(expr.split())


def guard(scope):
    if scope == 'length_ms IS NOT NULL':
        return '((length_ms IS NULL) OR '
    if scope == 'has_beats':
        return '((NOT has_beats) OR '
    return f'((NOT ({scope})) OR '


def required_by_guard(check, scope, wanted):
    prefix = guard(scope)
    if not check.startswith(prefix):
        return False
    body = check[len(prefix):-1]
    if body.startswith('((') and body.endswith('))'):
        body = body[1:-1]
    return wanted in body.split(' AND ') and ' OR ' not in body


def audit(data, mapping):
    tables, columns, scopes = mappings(mapping)
    attributes = {(n, t, k): spec for n, t, k, *spec in data['columns']}
    checks, indexes = defaultdict(list), defaultdict(list)
    for n, t, name, expr, valid in data['checks']:
        if n == 'heya_server' and valid:
            checks[t].append(normalize(expr))
    for n, t, name, *spec in data['indexes']:
        if n == 'heya_server':
            indexes[t].append((name, spec))

    def renamed(src, expr):
        def replace(m):
            return columns.get((src, m[0]), (None, m[0]))[1]
        return re.sub(r"'(?:''|[^'])*'|\b[a-z_]\w*\b", replace, normalize(expr))

    for key in ('columns', 'checks', 'indexes'):
        for n, t, name, *_ in data[key]:
            if n == 'public' and t not in tables:
                yield 'retired' if t == 'playlist_links' else 'unmapped', f'{t}.{name}', key
    by_name = {(n, name): spec for n, _, name, *spec in data['indexes']}
    for name in DISTANCE:
        old = by_name.get(('public', name), by_name.get(('old_audio', 'old_' + name)))
        new = by_name.get(('heya_server', name), by_name.get(('new_audio', 'new_' + name)))
        if old != new:
            yield 'index', 'sonic_analysis.' + name, (old, new)
        elif ('public', name) not in by_name or ('heya_server', name) not in by_name:
            note = 'compared on empty tables' if old else 'pgvector unavailable'
            yield 'distance', 'sonic_analysis.' + name, note

    # The last view is a UNION. Check the physical arms that turn old keys
    # into columns in addition to the direct projection from file_details.
    for table, body in re.findall(
            r'FROM heya_server\.(file_companions|file_stream_facts) f CROSS JOIN LATERAL \(VALUES(.*?)\) v\(',
            mapping, re.S):
        for source, target in [('file_id', 'file_id'), ('ordinal', 'ordinal')] + [
                ('value', key) for key in re.findall(r"'[^']+', f\.(\w+)", body)]:
            old = attributes['public', 'library_files_details', source]
            label = f'{table}.{target}'
            new = attributes.get(('heya_server', table, target))
            if new is None:
                yield 'missing', label, 'missing value column'
                continue
            if old[:2] != new[:2] or new[3:] != ['', '', None] or new[2] != (
                    source != 'value' or table == 'file_companions'):
                yield 'branch', label, (old, new)
            else:
                yield 'vertical', label, 'library_files_details.' + source
        if not any(entry == ['btree', True, False, True, None, [
                ['file_id', '-', 'uuid_ops', False, False, False],
                ['ordinal', '-', 'int4_ops', False, False, False]]] for _, entry in indexes[table]):
            yield 'unique', table + '.file_id', 'expected file and ordinal'
        if '(ordinal >= 0)' not in checks[table]:
            yield 'check', table + '.ordinal', 'expected a nonnegative ordinal'

    seen = set()
    for (n, s, k), old in sorted(attributes.items()):
        if n != 'public' or s not in tables:
            continue
        seen.add((s, k))
        label = f'{s}.{k}'
        if s.startswith('river_'):
            columns[s, k] = (s, k)
        if (s, k) not in columns:
            yield 'missing', label, 'unmapped'
            continue
        t, col = columns[s, k]
        dest = attributes.get(('heya_server', t, col))
        view = dest if s.startswith('river_') else attributes.get(('mapped', s, k))
        if dest is None or view is None:
            yield 'missing', label, 'missing target or projection'
            continue
        scope = normalize(scopes[s])
        old[0], dest[0] = normalize(old[0]), normalize(dest[0])
        if old[:2] != view[:2]:
            yield 'view', label, (old[:2], view[:2])
        for i, attr in enumerate(['type', 'collation', 'required', 'identity', 'generated', 'expression']):
            a, b = old[i], dest[i]
            if i == 5:
                a, b = renamed(s, a), normalize(b)
            if a == b:
                continue
            if attr == 'required' and a and not b:
                wanted = f'({col} IS NOT NULL)'
                if scope == f'{col} IS NOT NULL' or any(
                        x == f'(({scope}) = {wanted})' or required_by_guard(x, scope, wanted)
                        for x in checks[t]):
                    yield 'scoped-required', label, scope
                    continue
            yield attr, label, (a, b)
    for s, k in sorted(columns.keys() - seen):
        yield 'extra', f'{s}.{k}', 'absent from public'
    for n, s, name, expr, valid in sorted(data['checks']):
        if n != 'public' or s not in tables:
            continue
        old = renamed(s, expr)
        # PostgreSQL expands a leading BETWEEN to a nested AND. A dump and
        # restore flatten that pair. Keep both bounds and the following test.
        old = re.sub(r'^\(\((\((\w+\(\w+\)) >= \d+\) AND \(\2 <= \d+\))\) AND ',
                     r'(\1 AND ', old)
        scope = normalize(scopes[s])
        if old in checks[tables[s]]:
            continue
        wrapped = guard(scope) + old + ')'
        if wrapped in checks[tables[s]]:
            yield 'scoped-check', f'{s}.{name}', scope
        else:
            if (s in ('song_beats', 'song_edges') and name == s + '_version_check'
                    and old == '(version > 0)' and "(version <> '')" in checks['file_steps']):
                yield 'model-version', f'{s}.{name}', old
            else:
                yield 'check', f'{s}.{name}', old
    # pg_index lists keys in order, followed by INCLUDE columns. Compare
    # every term's collation, operator class, direction and NULL ordering.
    for n, s, name, *spec in sorted(data['indexes']):
        if n != 'public' or s not in tables:
            continue
        if s == 'sonic_analysis' and name in DISTANCE:
            continue
        method, unique, nulls, valid, predicate, keys = spec
        scope = normalize(scopes[s])
        where = renamed(s, predicate)
        cols = [[renamed(s, x), *flags] for x, *flags in keys]
        candidates = []
        for idx, (am, uq, nd, ok, cond, terms) in indexes[tables[s]]:
            if not ok or (method, unique, nulls) != (am, uq, nd):
                continue
            actual = [[normalize(x), *flags] for x, *flags in terms]
            if cols != actual:
                if (scope and ' = ' in scope and not where and not cond and
                    actual == [[scope.split(' = ')[0], '"default"', 'text_ops', False, False, False], *cols]):
                    yield 'prefix', f'{s}.{name}', idx
                    break
                continue
            cond = normalize(cond)
            candidates.append((idx, cond))
            # A global unique key can still be the same parent ID, e.g.
            # progress and lyric choices share (account_id,entity_id).
            if cond == where and (not scope or (unique and not where)):
                break
            flattened = where[1:-1] if where.startswith('((') and ') AND (' in where else where
            if (not where and cond in (f'({scope})', scope) or
                where and cond in (f'(({scope}) AND {where})', f'({flattened} AND ({scope}))',
                                   f'({flattened} AND {scope})')):
                yield 'scoped-index', f'{s}.{name}', idx
                break
        else:
            label = f'{s}.{name}'
            if label == 'library_files_details.library_files_details_media_marks':
                rewritten = ("((dv_profile IS NOT NULL) OR (codec_tag_string = ANY "
                             "(ARRAY['dvh1', 'dvhe', 'dva1', 'dvav'])) OR (hdr10plus = 'true') "
                             "OR (profile ~~* '%atmos%') OR (tag_title ~~* '%atmos%'))")
                matched = any(
                    am == method and (uq, nd, ok) == (unique, nulls, True) and
                    terms == cols and normalize(cond) == rewritten
                    for _, (am, uq, nd, ok, cond, terms) in indexes['file_stream_facts'])
                if matched:
                    yield 'vertical', label, rewritten
                    continue
            if label == 'song_beats.song_beats_measured':
                if spec == ['btree', False, False, True, None, keys] and cols == [
                        ['done_at', '-', 'timestamptz_ops', False, False, False]] and any(
                        entry == ['brin', False, False, True, None,
                                  [['done_at', '-', 'timestamptz_minmax_ops', False, False, False]]]
                        for _, entry in indexes['file_steps']):
                    yield 'measured', label, 'file_steps.done_at'
                    continue
            yield 'unique' if unique else 'index', label, (method, where, cols, candidates)


# A shared table cannot apply each source table's DEFAULT to all its rows.
# The writer or the scoped insert trigger supplies it. Keep the old value
# and column explicit so an unrelated missing default fails the rehearsal.
WRITER_DEFAULTS = {
    '0': """ai_months.micros background_rounds.changes credits.ordinal entities_details.ordinal
        entity_progress.play_count entity_progress.position file_segments.ordinal metadata_sync.cursor
        music_mix_lists.place music_mix_lists.turn preview_names_due.changes radio_directory.position
        song_lyrics_choices.shift_ms task_runs.added_count task_runs.changed_count task_runs.detected_count
        task_runs.failed_count task_runs.missing_count task_runs.online_count task_runs.processed_count
        task_runs.reused_count""",
    '1': 'music_mix_lists.revision music_tracks.disc_number',
    'now()': """backups.finished_at entity_progress.shelf_changed_at entity_progress.updated_at
        lists.updated_at named_faces.named_at radio_directory.due_at service_writes.started_at
        task_runs.queued_at task_runs.started_at trashed_files.removed_at unmeasured_songs.noted_at video_made.at""",
    'false': """entity_progress.continue_hidden entity_progress.finished entity_progress.of_song
        entity_progress.position_unknown list_items.queue_dj_added list_items.queue_removed
        list_items.queue_shuffle_added lists.queue_music_approximate lists.shuffle lists.unlearned
        music_collection_places.special task_runs.manual tv_series.anime""",
    'true': 'file_steps_fill.only_one radio_directory.single',
    'uuidv7()': 'file_segments.id list_items.id lists.id task_runs.id',
    "'local'": 'file_segments.source',
    "'00000000-0000-0000-0000-000000000000'::uuid": 'file_steps_fill.filled_to',
    "'off'": 'lists.repeat_mode',
    "'{}'::text[]": 'lists.tags song_lyrics_choices.hidden unmeasured_songs.parts',
}


def intended(kind, name, diff, tables, scopes):
    """Recognize only reviewed changes. Anything else needs investigation."""
    table, field = name.split('.', 1)
    target = tables.get(table)
    if kind.startswith('scoped-'):
        return 'conditioned on ' + scopes[table]
    if kind == 'prefix':
        return 'the scope is the first key in ' + diff
    if target == 'entity_specs' and field == 'kind':
        if (kind, diff) in [('required', (False, True)), ('generated', ('s', '')),
                            ('expression', (scopes[table].split(' = ')[1], ''))]:
            return 'the entity kind now selects the row family'
    if target == 'file_mix':
        if field == 'version' and (kind, diff) in [
            ('type', ('smallint', 'text')), ('collation', ('-', '"default"')),
            ('expression', ('1', ''))]:
            return 'file_steps owns text model versions and the comparison casts to smallint'
        if kind == 'model-version':
            return 'model versions now follow the nonempty text rule in file_steps'
        if name == 'song_beats.measured_at' and kind == 'expression' and diff == ('now()', ''):
            return 'file_steps records completion time'
    if field == 'id' and target in ('work', 'library_deltas'):
        if (kind, diff) in [('identity', ('a', '')),
                            ('expression', ('', f"nextval('{target}_source_id'::regclass)"))]:
            return 'shared sequence with a separate key per scope'
    if kind == 'expression' and diff == ('', 'uuidv7()') and name in (
            'playback_plans.playback_id', 'service_writes.link_id'):
        return 'the child uses its parent row and ID'
    if kind == 'expression' and not diff[1] and name in WRITER_DEFAULTS.get(diff[0], '').split():
        return 'the scoped writer or insert trigger supplies the value'
    if kind == 'retired':
        return 'the transfer requires the obsolete playlist_links table to be empty'
    if kind == 'distance':
        return 'optional vector index, built separately'
    if kind == 'vertical':
        return 'probe columns and companion columns occupy separate rows'
    if kind == 'measured':
        return 'file_steps_done covers all completed steps with BRIN instead of a beats-only B-tree'
    return None


def main():
    mapping = (HERE / 'compare.sql').read_text()
    tables, columns, scopes = mappings(mapping)
    data = catalog(mapping)
    if not columns or not any(n == 'public' and t == 'entities' for n, t, *_ in data['columns']):
        raise SystemExit('Both the original and the transferred schema are required.')
    problems = changes = 0
    for kind, name, diff in audit(data, mapping):
        reason = intended(kind, name, diff, tables, scopes)
        changes += 1
        problems += reason is None
        print('intended' if reason else 'DEFECT', kind, name, repr(diff), reason or '')
    for category, values in data.items():
        total = sum(n == 'public' for n, *_ in values)
        print(total, category)
    print(len(columns), 'mapped columns plus River,', changes, 'deviations,', problems, 'unexplained')
    return int(bool(problems))


if __name__ == '__main__':
    sys.exit(main())
