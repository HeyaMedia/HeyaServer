//! Match typed local children against the verified links of their parent edition.
mod aired;
mod guard;
pub(crate) mod parts;
mod read;
mod resolve;
mod sequence;

use super::{
    Tx, documents, evidence, listed, snapshots,
    writer::{NFO_ORDINAL, PROVIDER_ORDINAL, drop_superseded_nfo},
};
use anyhow::{Result, bail};
use heya_metadata_client::{
    Client,
    api::{Claims, Detail, Edition, Link, LinkQuery, Record, SeasonRange},
};
pub(super) use resolve::near;
use serde::Serialize;
use sqlx::{PgConnection, PgPool};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

pub(super) use guard::{holds as season_holds, names as sidecar_names};
pub(crate) use read::EditionCache;

pub(super) async fn same_series_episode(
    pool: &PgPool,
    id: Uuid,
    local: &str,
    remote: &str,
    record: &Record,
) -> Result<bool> {
    fn slot(order: &str) -> Option<(u64, u32, u32)> {
        let mut parts = order.split('/');
        let values = (
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
            parts.next()?.parse().ok()?,
        );
        (parts.next().is_none() && values.0 > 0 && values.1 > 0 && values.2 > 0).then_some(values)
    }
    let (Some((a, season, _)), Some((b, target, _))) = (slot(local), slot(remote)) else {
        return Ok(false);
    };
    if a != b || season.abs_diff(target) > 1 {
        return Ok(false);
    }
    let title: Option<String> = sqlx::query_scalar(
        "SELECT e.title FROM entities e JOIN tv_seasons p ON p.id=e.parent_id
         JOIN entity_metadata m ON m.entity_id=p.id AND m.season_order IS NULL
         WHERE e.id=$1 AND e.available AND e.kind='episode'",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    let key = resolve::episode_title(&record.title);
    Ok(key.chars().count() >= 4
        && !key.starts_with("episode ")
        && title.is_some_and(|s| resolve::episode_title(&s) == key))
}

struct Parent {
    kind: String,
    number: Option<i32>,
    ids: Claims,
    entity_id: Uuid,
    language: String,
    record: Record,
    revision: i64,
    title: String,
    year: Option<i32>,
    artist_id: Option<Uuid>,
    artist_record: Option<Box<Record>>,
}

#[derive(sqlx::FromRow)]
struct Child {
    id: Uuid,
    kind: String,
    title: String,
    creator: Option<String>,
    year: Option<i32>,
    disc: Option<i32>,
    number: Option<i32>,
    absolute: Option<i32>,
    duration_ms: Option<i64>,
}

#[derive(sqlx::FromRow)]
struct Scope {
    kind: String,
    title: String,
    year: Option<i32>,
    number: Option<i32>,
    order_choice: Option<String>,
    parent_key: Option<String>,
    /// No edition of this item is saved.
    first: bool,
}

#[derive(Default, Serialize, schemars::JsonSchema)]
pub struct Report {
    pub(crate) scopes: u64,
    pub(crate) bound: u64,
}

/// Reuse the parent refresh lane for new children. This runs inside the scan transaction.
pub async fn queue(conn: &mut PgConnection, scopes: Vec<Uuid>) -> sqlx::Result<()> {
    // A refresh that is due may be running and have read its children already.
    // Writing the row makes it start over, or the new child stays unbound.
    sqlx::query(
        "UPDATE entity_metadata m SET next_retry_at=now(),attempts=0,last_error=NULL
        FROM entities e JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
        JOIN libraries_config c ON c.library_id=l.id AND c.library_path_id IS NULL
          AND c.key='metadata_lookups' AND c.value='true'
        WHERE e.id=m.entity_id AND e.id=ANY($1) AND e.available
          AND e.kind IN ('series','season','artist','album') AND m.match_state='ready'
          AND (m.next_retry_at IS NULL OR m.next_retry_at<=now())",
    )
    .bind(scopes)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn backfill(
    pool: &PgPool,
    library: Option<&str>,
    limit: i64,
    retry_errors: bool,
) -> Result<u64> {
    let mut conn = pool.acquire().await?;
    let tagged = super::storefront::queue(&mut conn, None, library, limit).await?;
    let remaining = limit - tagged as i64;
    if remaining <= 0 {
        return Ok(tagged);
    }
    let parents =
        snapshots::queue_page(&mut conn, library, None, remaining, retry_errors, false).await?;
    Ok(tagged + parents)
}

pub(super) async fn reconcile_series(pool: &PgPool, client: &Client, id: Uuid) -> Result<usize> {
    use super::work::Job;
    use anyhow::Context;

    let job = Job::series(pool, id)
        .await
        .context("expected a matched series with a saved edition and metadata lookups enabled")?;
    let mut cache = EditionCache::default();
    let language = heya_metadata_client::api::locale(job.language.as_deref());
    if let (Some(target), Some(lang)) = (job.provider, language) {
        cache.prefetch(client, vec![target], lang, 2, false).await;
    }
    // Revalidate the parent first. New episode metadata can advance its link
    // revision even if the series title and original numbering haven't changed.
    snapshots::refresh_one(pool, client, &job, &mut cache).await?;
    let mut count = 1;
    if let Some(lang) = language {
        let published: Vec<_> = cache.batch.keys().copied().collect();
        let mut parents = Vec::new();
        let mut remaining = Vec::new();
        for season in Job::saved_seasons(pool, id, &published).await? {
            if heya_metadata_client::api::locale(season.language.as_deref()) != language {
                continue;
            }
            if season
                .provider
                .is_some_and(|id| cache.batch.contains_key(&id))
            {
                snapshots::refresh_one(pool, client, &season, &mut cache).await?;
                parents.push(season.id);
                count += 1;
            } else {
                remaining.push(season);
            }
        }
        for episode in Job::bound_children(pool, &parents, &published).await? {
            if heya_metadata_client::api::locale(episode.language.as_deref()) == language {
                snapshots::refresh_one(pool, client, &episode, &mut cache).await?;
                count += 1;
            }
        }
        // Large casts can fill the entire bulk page before any seasons fit.
        // Retry only saved seasons with gaps. Depth zero still includes their
        // episode links and never queues a whole series of missing documents.
        for group in remaining.chunks(8) {
            let ids = group.iter().filter_map(|season| season.provider).collect();
            cache.prefetch(client, ids, lang, 0, false).await;
            for season in group {
                if season
                    .provider
                    .is_some_and(|id| cache.batch.contains_key(&id))
                {
                    snapshots::refresh_one(pool, client, season, &mut cache).await?;
                    count += 1;
                }
            }
        }
    }
    for child in Job::mapped_children(pool, id).await? {
        snapshots::refresh_one(pool, client, &child, &mut cache).await?;
        count += 1;
    }
    Ok(count)
}

#[derive(Default)]
pub(super) struct Prepared {
    bindings: Vec<Binding>,
    order: Option<SeriesOrder>,
    saved_artist_credit: bool,
    guard: Option<guard::Guard>,
    tracks_differ: bool,
    seen: Vec<Uuid>,
}

impl Prepared {
    /// The children that were read, and so are not missed.
    pub(super) fn seen(&self) -> &[Uuid] {
        &self.seen
    }

    /// The album's record lists tracks, and no song of ours is one of them.
    pub(super) fn tracks_differ(&self) -> bool {
        self.tracks_differ
    }

    pub(super) fn confirms_artist(&self) -> bool {
        self.saved_artist_credit || self.bindings.iter().any(|binding| binding.confirms_artist)
    }
}

struct SeriesOrder {
    series: Uuid,
    language: String,
    links: Vec<Link>,
    ranges: Vec<SeasonRange>,
}

pub(super) async fn prepare(
    pool: &PgPool,
    client: &Client,
    scope: Uuid,
    edition: &Edition,
    cache: &mut EditionCache,
) -> Result<Prepared> {
    if !matches!(
        edition.record.detail,
        Detail::Tv(_)
            | Detail::Anime(_)
            | Detail::Season(_)
            | Detail::AnimeSeason(_)
            | Detail::Artist(_)
            | Detail::Release(_)
            | Detail::ReleaseGroup(_)
    ) {
        return Ok(Prepared::default());
    }
    let Some(local) = sqlx::query_as::<_,Scope>("SELECT e.kind,e.title,e.year,s.season_number AS number,
        m.season_order AS order_choice,p.document_key AS parent_key,m.document_key IS NULL AS first
        FROM entities e LEFT JOIN tv_seasons s ON s.id=e.id
        LEFT JOIN entity_metadata m ON m.entity_id=e.id LEFT JOIN entity_metadata p ON p.entity_id=e.parent_id
        WHERE e.id=$1 AND e.available").bind(scope).fetch_optional(pool).await? else { return Ok(Prepared::default()); };
    let absolute = local.kind == "season" && local.order_choice.as_deref() == Some("absolute");
    let children = sqlx::query_as::<_,Child>(
        "SELECT e.id,e.kind,e.title,e.year,e.duration_ms,t.disc_number AS disc,s.absolute_number AS absolute,
                CASE WHEN $2 THEN s.absolute_number ELSE coalesce(t.track_number,s.episode_number,n.season_number) END AS number,
                CASE e.kind WHEN 'album' THEN p.title WHEN 'track' THEN coalesce(
                    (SELECT string_agg(a.title,' & ' ORDER BY a.title,a.id) FROM music_credits c
                     JOIN entities a ON a.id=c.artist_id WHERE c.entity_id=e.id AND c.role='performer'
                       AND c.record IS NULL),gp.title) END AS creator
         FROM entities e JOIN entities p ON p.id=e.parent_id LEFT JOIN entities gp ON gp.id=p.parent_id
         LEFT JOIN tv_episodes s ON s.id=e.id LEFT JOIN tv_seasons n ON n.id=e.id
         LEFT JOIN music_tracks t ON t.id=e.id LEFT JOIN entity_metadata m ON m.entity_id=e.id
         WHERE p.id=$1 AND e.available AND (m.entity_id IS NULL OR ((m.match_state='no_match'
             OR (m.match_state='needs_review' AND m.lookup_request_key=m.acoustid_receipt))
           AND m.provider_entity_key IS NULL AND m.dismissed_fingerprint IS NULL
           AND m.review_choice_key IS NULL))
         ORDER BY e.id",
    ).bind(scope).bind(absolute).fetch_all(pool).await?;
    // An album may match before its artist. Use the independent tag and the
    // resolved group as evidence, without submitting the album for rebinding.
    let saved: Vec<(Uuid, String, String, i32)> = if local.kind == "artist" {
        sqlx::query_as(
            "SELECT m.provider_entity_key,d.value,e.title,e.year FROM entities e
             JOIN entity_metadata m ON m.entity_id=e.id AND m.match_state='ready'
             JOIN entities_details d ON d.entity_id=e.id AND d.key='musicbrainz' AND d.ordinal=0
             WHERE e.parent_id=$1 AND e.available AND e.kind='album' AND e.year IS NOT NULL
               AND m.provider_entity_key IS NOT NULL AND m.dismissed_fingerprint IS NULL
               AND NOT EXISTS (SELECT FROM entity_metadata a WHERE a.entity_id=$1
                   AND a.provider_entity_key IS NOT NULL)",
        )
        .bind(scope)
        .fetch_all(pool)
        .await?
    } else {
        Vec::new()
    };
    // `Title - 05` gives no season. It is season 1 only when the series has
    // one regular season. Otherwise a published absolute position places it.
    let mut children = children;
    if local.kind == "season" && !absolute {
        let bare = crate::library::absolute_only(&mut *pool.acquire().await?, scope).await?;
        if !bare.is_empty() && !single_season(local.parent_key.as_deref()).await? {
            children.retain(|child| !bare.contains(&child.id));
        }
    }
    // A season can hold matches that its sidecars contradict.
    let mut guard = None;
    if local.kind == "season"
        && let Some(key) = local.parent_key.as_deref()
    {
        let parent: Edition = serde_json::from_value(documents::document(key).await?)?;
        if matches!(parent.record.detail, Detail::Anime(_))
            && let Some(series) = sqlx::query_scalar("SELECT parent_id FROM entities WHERE id=$1")
                .bind(scope)
                .fetch_optional(pool)
                .await?
        {
            guard = guard::Guard::read(client, series, &parent.record).await?;
        }
    }
    // A matched season can still contain files in another provider's order.
    // A new album shows its tracks even when its songs have their own lookups.
    let new_album = local.kind == "album" && local.first;
    if children.is_empty() && saved.is_empty() && local.kind != "series" && !new_album {
        return Ok(Prepared {
            guard,
            ..Prepared::default()
        });
    }
    let parent_edition = match local.parent_key.as_deref() {
        Some(key) if absolute || local.kind == "album" => Some(serde_json::from_value::<Edition>(
            documents::document(key).await?,
        )?),
        _ => None,
    };
    let actual = if absolute {
        let Some(parent) = parent_edition.as_ref() else {
            return Ok(Prepared::default());
        };
        parent
    } else {
        edition
    };
    let kind = if local.kind == "series" {
        evidence::detail_kind(&actual.record.detail).to_owned()
    } else {
        local.kind
    };
    let ids = evidence::local_details(&mut *pool.acquire().await?, scope).await?;
    let artist_record = if kind == "album" {
        parent_edition.as_ref().map(|p| Box::new(p.record.clone()))
    } else {
        None
    };
    // A season grouped by air year keeps that year in the library. Follow
    // only the provider season selected by the series matcher for its links.
    let number = match (&actual.record.detail, local.number) {
        _ if absolute => None,
        (Detail::Season(season), Some(1900..=2100)) if local.order_choice.is_none() => {
            Some(season.number)
        }
        _ => local.number,
    };
    let parent = Parent {
        kind,
        number,
        ids,
        entity_id: actual.record.id,
        language: actual.record.language.clone(),
        record: actual.record.clone(),
        revision: actual.revision,
        title: local.title,
        year: local.year,
        artist_id: artist_record.as_ref().map(|record| record.id),
        artist_record,
    };
    let mut sources = BTreeSet::new();
    let mut listed = Vec::new();
    let mut links =
        match read::scope(client, &parent, cache, &mut sources, &children, &mut listed).await {
            Ok(links) => links,
            Err(read::Error::Limit | read::Error::Invalid | read::Error::Pending) => {
                return Ok(Prepared::default());
            }
            Err(read::Error::Remote(err)) => return Err(err.into()),
            Err(read::Error::Changed) => bail!("metadata hierarchy revision changed"),
        };
    if links.iter().any(|link| link.relation == "source_season")
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT FROM tv_series WHERE id=$1 AND order_choice='files')",
        )
        .bind(scope)
        .fetch_one(pool)
        .await?
    {
        own_seasons(&mut links);
    }
    // A season synthesized from TVDB placements must use the same evidence
    // check as its series, even when only the season gets refreshed.
    if matches!(
        parent.record.detail,
        Detail::Season(_) | Detail::AnimeSeason(_)
    ) && parent.record.ids.contains_key("tvdb_order")
    {
        let series: Option<Uuid> = sqlx::query_scalar(
            "SELECT s.id FROM entities p JOIN entities s ON s.id=p.parent_id
             WHERE p.id=$1 AND p.available AND s.available AND s.kind='series'
               AND s.library_id=p.library_id",
        )
        .bind(scope)
        .fetch_optional(pool)
        .await?;
        return Ok(Prepared {
            order: series.map(|series| SeriesOrder {
                series,
                language: parent.language,
                links,
                ranges: Vec::new(),
            }),
            guard,
            ..Prepared::default()
        });
    }
    let tracks_differ = new_album && super::storefront::none_listed(pool, scope, &listed).await?;
    let ids: Vec<_> = children.iter().map(|child| child.id).collect();
    let facts: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT DISTINCT ON (entity_id,key) entity_id,key,value
        FROM entities_details d WHERE entity_id=ANY($1) AND ordinal<$2
          AND key IN ('musicbrainz','musicbrainz_release','apple')
          -- Nobody knows this ID any more, so it rules nothing out.
          AND NOT (key='musicbrainz' AND EXISTS (SELECT FROM entity_metadata m
              WHERE m.entity_id=d.entity_id AND m.last_error=$3))
        ORDER BY entity_id,key,ordinal",
    )
    .bind(ids)
    .bind(PROVIDER_ORDINAL)
    .bind(evidence::STORE_ID_GONE)
    .fetch_all(pool)
    .await?;
    let mut by_child = BTreeMap::<Uuid, Claims>::new();
    for (id, key, value) in facts {
        if evidence::usable_claim(&key, &value) {
            by_child.entry(id).or_default().insert(key, value);
        }
    }
    if parent.kind == "album" {
        // A track may own several encodes. Only use a code on which the
        // current files agree. Other tags stay in the local probe record.
        let codes: Vec<(Uuid, String)> = sqlx::query_as(
            "WITH codes AS (
                SELECT ef.entity_id, upper(translate(d.value,'- ','')) AS code
                FROM entities e JOIN entity_files ef ON ef.entity_id=e.id
                JOIN library_files f ON f.id=ef.file_id AND f.status='ok' AND NOT f.rescan_needed
                JOIN library_files_details d ON d.file_id=f.id AND d.key='probe_music_tag_isrc'
                WHERE e.parent_id=$1 AND e.available AND e.kind='track'
            ) SELECT entity_id,min(code) FROM codes GROUP BY entity_id
              HAVING min(code)=max(code) AND min(code) ~ '^[A-Z]{2}[A-Z0-9]{3}[0-9]{7}$'",
        )
        .bind(scope)
        .fetch_all(pool)
        .await?;
        for (id, code) in codes {
            by_child.entry(id).or_default().insert("isrc".into(), code);
        }
    }
    // A recording that a song's tag named wrongly does not bind it again, and
    // that recording's code says nothing about the song.
    let songs: Vec<_> = children.iter().map(|child| child.id).collect();
    let refused = super::listed::tagged::rejected(pool, &songs, &links).await?;
    for (song, wrong) in &refused {
        let Some(claims) = by_child.get_mut(song) else {
            continue;
        };
        let theirs = claims.get("isrc").is_some_and(|code| {
            links
                .iter()
                .filter(|link| link.entity_id.is_some_and(|id| wrong.contains(&id)))
                .filter_map(|link| link.external_ids.get("isrc"))
                .flat_map(|codes| codes.split([',', ';']))
                .any(|other| other.replace(['-', ' '], "").eq_ignore_ascii_case(code))
        });
        if theirs {
            claims.remove("isrc");
        }
    }
    let generic: Vec<_> = children
        .iter()
        .filter(|child| {
            child.kind == "episode"
                && child
                    .number
                    .is_some_and(|n| child.title == format!("Episode {n}"))
        })
        .map(|child| child.id)
        .collect();
    let segments = parts::titles(pool, &generic).await?;
    let empty = Claims::new();
    let mut bindings: Vec<_> = children
        .iter()
        .filter_map(|child| {
            let binding = resolve::binding(
                &parent,
                child,
                by_child.get(&child.id).unwrap_or(&empty),
                &links,
            )?;
            // A numbered slot alone cannot overrule the file's own segment title.
            // Other orders may reuse that number for a different episode.
            if let Some(titles) = segments.get(&child.id)
                && !titles.iter().all(|title| {
                    links.iter().any(|link| {
                        link.entity_id == Some(binding.entity_id)
                            && std::iter::once(&link.title)
                                .chain(link.titles.values())
                                .any(|name| parts::same_title(title, name))
                    })
                })
            {
                return None;
            }
            Some(binding)
        })
        .collect();
    if parent.kind == "artist"
        && let Some(artist) = parent.record.ids.get("musicbrainz")
        && evidence::tag_mbid(artist).is_some()
    {
        let mut budget = 8;
        for album in &children {
            if by_child.contains_key(&album.id) || bindings.iter().any(|b| b.local_id == album.id) {
                continue;
            }
            let Some(group) = resolve::joint_single(&parent.record, album, &links) else {
                continue;
            };
            let Some(track) = local_single(pool, album.id, artist).await? else {
                continue;
            };
            if !resolve::title(&track.title, group) {
                continue;
            }
            if budget == 0 {
                break;
            }
            budget -= 1;
            let Some(remote) = read::single_recording(client, cache, &parent, group).await else {
                continue;
            };
            if resolve::title(&track.title, &remote)
                && track
                    .duration_ms
                    .zip(remote.duration_ms)
                    .is_some_and(|(a, b)| a > 0 && b > 0 && a.abs_diff(b) <= 1500)
                && let (Some(group_id), Some(recording_id)) = (group.entity_id, remote.entity_id)
            {
                bindings.push(Binding::new(&parent, album, group_id, group));
                bindings.push(Binding::new(&parent, &track, recording_id, &remote));
            }
        }
    }
    bindings.retain(|binding| {
        !refused
            .get(&binding.local_id)
            .is_some_and(|wrong| wrong.contains(&binding.entity_id))
    });
    if matches!(
        parent.record.detail,
        Detail::Season(_) | Detail::AnimeSeason(_)
    ) {
        aired::titled::keep_apart(pool, &mut bindings, &links).await?;
    }
    if local.order_choice.is_none()
        && matches!(parent.record.detail, Detail::Season(_))
        && children.len().saturating_sub(bindings.len()) >= 3
    {
        sequence::extend(
            pool,
            client,
            scope,
            &parent,
            &children,
            &links,
            &mut bindings,
        )
        .await?;
    }
    let saved_artist_credit = !saved.is_empty()
        && links.iter().any(|link| {
            let Some(target) = link.target.as_ref() else {
                return false;
            };
            link.relation == "release_group"
                && target.scheme == "musicbrainz"
                && target.kind == "release_group"
                && link.credits.iter().any(|c| {
                    c.id.is_some()
                        && c.id.as_ref() == parent.record.ids.get("musicbrainz")
                        && c.name.trim().to_lowercase() == parent.title.trim().to_lowercase()
                })
                && saved.iter().any(|(id, tag, title, year)| {
                    link.entity_id == Some(*id)
                        && target.value == *tag
                        && link.title.trim().to_lowercase() == title.trim().to_lowercase()
                        && link
                            .date
                            .as_deref()
                            .and_then(|d| d.get(..4))
                            .and_then(|d| d.parse::<i32>().ok())
                            == Some(*year)
                })
        });
    if parent.kind == "tv"
        && children
            .iter()
            .any(|c| matches!(c.number, Some(1900..=2100)))
    {
        // Never attach a year folder to a season already represented by a
        // numbered folder. Multiple matching start years are ambiguous too.
        let claimed: Vec<Uuid> = sqlx::query_scalar(
            "SELECT m.provider_entity_key FROM entities s JOIN entity_metadata m ON m.entity_id=s.id
             WHERE s.parent_id=$1 AND s.available AND m.provider_entity_key IS NOT NULL",
        ).bind(scope).fetch_all(pool).await?;
        let mut unique = BTreeSet::new();
        let mut duplicates = BTreeSet::new();
        for binding in &bindings {
            if !unique.insert(binding.entity_id) {
                duplicates.insert(binding.entity_id);
            }
        }
        bindings.retain(|b| !claimed.contains(&b.entity_id) && !duplicates.contains(&b.entity_id));
    }
    if parent.kind == "anime" && matches!(parent.record.detail, Detail::Anime(_)) {
        guard = guard::Guard::new(scope, &parent.language, &links);
        if let Some(guard) = &mut guard {
            guard.read_seasons(client, &links).await?;
        }
    }
    let order = match parent.record.detail {
        Detail::Tv(series) | Detail::Anime(series)
            if matches!(parent.kind.as_str(), "tv" | "anime")
                && (!series.season_order.is_empty()
                    || links.iter().any(|link| link.relation == "placement")) =>
        {
            Some(SeriesOrder {
                series: scope,
                language: parent.language,
                links,
                ranges: series.season_order,
            })
        }
        _ => None,
    };
    Ok(Prepared {
        bindings,
        order,
        saved_artist_credit,
        guard,
        tracks_differ,
        seen: children.iter().map(|child| child.id).collect(),
    })
}

/// Give a series the seasons of its provider in place of TheXEM's.
fn own_seasons(links: &mut Vec<Link>) {
    let replaced: BTreeSet<_> = links
        .iter()
        .filter(|link| link.relation == "source_season")
        .filter_map(|link| link.position)
        .collect();
    links.retain(|link| {
        link.relation != "season"
            || link.source.as_deref() != Some("thexem")
            || link.position.is_none_or(|n| !replaced.contains(&n))
    });
    for link in links.iter_mut().filter(|l| l.relation == "source_season") {
        link.relation = "season".into();
    }
}

/// Editions of a release group that songs are compared with.
const LISTED_EDITIONS: usize = 8;

/// The tracks of the record an album is matched to. For a release group they
/// are those of the edition chosen for the files, else of the tagged one, or of
/// the few editions that fit the files best, one list each.
pub(super) async fn track_list(
    pool: &PgPool,
    client: &Client,
    album_id: Uuid,
    document: &str,
    tagged_release: Option<&str>,
) -> Result<Vec<Vec<Link>>> {
    let album: Edition = serde_json::from_value(documents::document(document).await?)?;
    let language = album.record.language.clone();
    let read = async |id: Uuid, relation: &str| -> Result<Vec<Link>> {
        let mut links = Vec::new();
        for offset in (0..1000).step_by(100) {
            let query = LinkQuery {
                language: Some(language.clone()),
                relation: Some(relation.into()),
                offset: Some(offset),
                limit: Some(100),
                ..Default::default()
            };
            let page = client.links(id, &query).await?;
            links.extend(page.links);
            if page.next.is_none() {
                break;
            }
        }
        Ok(links)
    };
    // A record that came from a store lists `store_track` instead.
    let tracks = async |id: Uuid| -> Result<Vec<Link>> {
        let mut links = read(id, "track").await?;
        links.extend(read(id, "store_track").await?);
        Ok(links)
    };
    match album.record.detail {
        Detail::Release(_) => Ok(vec![tracks(album.record.id).await?]),
        Detail::ReleaseGroup(_) => {
            let releases = read(album.record.id, "release").await?;
            let editions = |tagged: Option<&str>| -> BTreeSet<Uuid> {
                releases
                    .iter()
                    .filter(|link| {
                        link.target.as_ref().is_some_and(|t| {
                            t.kind == "release"
                                && tagged
                                    .is_none_or(|id| t.scheme == "musicbrainz" && t.value == id)
                        })
                    })
                    .filter_map(|link| link.entity_id)
                    .collect()
            };
            // The edition that was compared with all the files, when it is
            // theirs, says more than one tag.
            let chosen: Option<Uuid> = sqlx::query_scalar(
                "SELECT record_id FROM album_editions
                 WHERE album_id=$1 AND state IN ('all','most')",
            )
            .bind(album_id)
            .fetch_optional(pool)
            .await?
            .flatten();
            if let Some(id) = chosen
                && releases.iter().any(|link| link.entity_id == Some(id))
            {
                return Ok(vec![tracks(id).await?]);
            }
            // A tag can name an edition that the record does not have.
            let mut wanted = editions(tagged_release);
            if wanted.is_empty() {
                wanted = editions(None);
            }
            let mut lists = Vec::new();
            for id in wanted {
                lists.push(tracks(id).await?);
            }
            if lists.len() > LISTED_EDITIONS {
                let songs = listed::songs(pool, album_id).await?;
                lists.sort_by_cached_key(|list| std::cmp::Reverse(listed::agreement(&songs, list)));
                lists.truncate(LISTED_EDITIONS);
            }
            Ok(lists)
        }
        _ => Ok(Vec::new()),
    }
}

/// The recording a song's tagged MusicBrainz ID names on a track list: the
/// one a lookup of that ID answers with. Any other tagged ID has to agree.
/// An ISRC is not enough by itself, as lookups answered differently for some.
pub(super) fn listed_recording(ids: &Claims, links: &[Link]) -> Option<Uuid> {
    let tagged = ids.get("musicbrainz")?;
    let mut found = None;
    for link in links.iter().filter(|link| link.relation == "track") {
        let Some(target) = link.target.as_ref() else {
            continue;
        };
        if target.kind != "recording" || target.scheme != "musicbrainz" || &target.value != tagged {
            continue;
        }
        let agrees = ids.iter().all(|(scheme, value)| {
            matches!(
                scheme.as_str(),
                "musicbrainz" | "musicbrainz_release" | "isrc"
            ) || link.external_ids.get(scheme) == Some(value)
        });
        let id = link.entity_id.filter(|id| !id.is_nil())?;
        if !agrees || found.is_some_and(|other| other != id) {
            return None;
        }
        found = Some(id);
    }
    found
}

async fn single_season(series_key: Option<&str>) -> Result<bool> {
    let Some(key) = series_key else {
        return Ok(false);
    };
    let edition: Edition = serde_json::from_value(documents::document(key).await?)?;
    Ok(matches!(
        edition.record.detail,
        Detail::Tv(series) | Detail::Anime(series)
            if series.seasons == Some(1) && series.season_order.is_empty()
    ))
}

/// Do not mistake a partially collected album or a guest appearance for
/// an eponymous single. The file must independently identify the artist.
async fn local_single(pool: &PgPool, album: Uuid, artist: &str) -> sqlx::Result<Option<Child>> {
    sqlx::query_as(
        "SELECT t.id,t.kind,t.title,t.year,t.duration_ms,tr.disc_number AS disc,
                tr.track_number AS number,NULL::integer AS absolute,NULL::text AS creator
         FROM entities t JOIN music_tracks tr ON tr.id=t.id
         JOIN entity_files x ON x.entity_id=t.id AND x.library_id=t.library_id
         JOIN library_files f ON f.id=x.file_id AND f.status='ok' AND f.class='primary'
         JOIN library_files_details d ON d.file_id=f.id
            AND d.key IN ('probe_music_tag_musicbrainz_artistid','probe_music_tag_tracktotal',
                          'probe_music_tag_releasetype','probe_music_tag_disctotal')
         WHERE t.parent_id=$1 AND t.available AND t.kind='track' AND NOT f.rescan_needed
           AND tr.disc_number=1 AND tr.track_number=1 AND t.duration_ms>0
           AND NOT EXISTS (SELECT FROM entity_metadata m WHERE m.entity_id=t.id
               AND NOT coalesce(m.match_state='needs_review'
                   AND m.lookup_request_key=m.acoustid_receipt,false))
           AND NOT EXISTS (SELECT FROM entities o WHERE o.parent_id=$1 AND o.id<>t.id AND o.available)
           AND NOT EXISTS (SELECT FROM entity_files y WHERE y.entity_id=t.id AND y.file_id<>f.id)
           AND NOT EXISTS (SELECT FROM library_files_details code WHERE code.file_id=f.id
               AND (code.key='probe_music_tag_musicbrainz_trackid' OR (code.key='probe_music_tag_isrc'
                   AND translate(code.value,'- ','') ~* '^[a-z]{2}[a-z0-9]{3}[0-9]{7}$')))
         GROUP BY t.id,tr.id
         HAVING count(DISTINCT f.id)=1
            AND bool_and(lower(d.value)=$2) FILTER (WHERE d.key='probe_music_tag_musicbrainz_artistid')
            AND bool_and(d.value='1') FILTER (WHERE d.key='probe_music_tag_tracktotal')
            AND bool_and(d.key<>'probe_music_tag_disctotal' OR d.value='1')
            AND bool_and(lower(d.value)='single') FILTER (WHERE d.key='probe_music_tag_releasetype')",
    )
    .bind(album)
    .bind(artist)
    .fetch_optional(pool)
    .await
}

pub(super) struct Binding {
    local_id: Uuid,
    title: String,
    entity_id: Uuid,
    language: String,
    confirms_artist: bool,
    preview: Vec<(&'static str, String)>,
}

impl Binding {
    fn new(parent: &Parent, child: &Child, id: Uuid, link: &Link) -> Self {
        let mut preview = Vec::new();
        if child.kind == "episode" && link.relation == "episode" {
            if let Some(text) = link.overview.as_deref().and_then(super::writer::clean) {
                preview.push(("overview", text.to_owned()));
            }
            // TMDB supplies a relative still path on season links. Never
            // construct a fetch URL from an arbitrary host or nested path.
            if let Some(file) = link
                .image
                .as_deref()
                .and_then(|path| path.strip_prefix('/'))
                && file.len() <= 128
                && file.ends_with(".jpg")
                && file[..file.len() - 4]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric())
                && link
                    .target
                    .as_ref()
                    .is_some_and(|t| t.scheme == "tmdb_order")
            {
                preview.push((
                    "artwork_still",
                    format!("https://image.tmdb.org/t/p/w780/{file}"),
                ));
            }
            preview.retain(|(name, value)| {
                crate::keys::Key::lookup(crate::keys::Scope::Entity, name)
                    .is_ok_and(|key| key.parse(value).is_ok())
            });
        }
        // A release group can corroborate an artist only with a matching
        // release year and a sole credit for that same artist MBID.
        let confirms_artist = child.kind == "album"
            && link.relation == "release_group"
            && child.year.is_some_and(|year| {
                link.date
                    .as_deref()
                    .and_then(|date| date.get(..4))
                    .and_then(|year| year.parse::<i32>().ok())
                    == Some(year)
            })
            && matches!(link.credits.as_slice(), [credit] if credit.id.as_ref()
                .is_some_and(|id| parent.record.ids.get("musicbrainz") == Some(id)));
        Self {
            local_id: child.id,
            title: child.title.clone(),
            entity_id: id,
            language: parent.language.clone(),
            confirms_artist,
            preview,
        }
    }
}

/// Bind what a reading of `read` found about the items below it.
pub(super) async fn apply(tx: &mut Tx<'_>, read: Uuid, prepared: Prepared) -> Result<u64> {
    // A refused episode without details waits for nothing, and the reason can
    // be gone. Each reading of its season or show gives it one more try.
    sqlx::query(
        "UPDATE entity_metadata m SET next_retry_at=now(),attempts=0
         FROM entities e WHERE m.entity_id=e.id AND e.available AND e.kind='episode'
           AND e.parent_id IN (SELECT $1 UNION ALL SELECT id FROM entities WHERE parent_id=$1)
           AND m.match_state='ready' AND m.last_error='binding_conflict'
           AND m.document_key IS NULL AND m.next_retry_at IS NULL
           AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL",
    )
    .bind(read)
    .execute(&mut **tx)
    .await?;
    let Prepared {
        mut bindings,
        order,
        guard,
        ..
    } = prepared;
    // Free contradicted records before anything else claims an episode.
    let sidecars = match &guard {
        Some(guard) => Some(guard.release(tx).await?),
        None => None,
    };
    if let Some(guard) = &guard {
        bindings.extend(guard.count_on(tx).await?);
    }
    let allowed = |local: Uuid, provider: Uuid| {
        sidecars
            .as_ref()
            .is_none_or(|s| !s.contradicts(local, provider))
    };
    if let Some(SeriesOrder {
        series,
        language,
        links,
        ranges,
    }) = order
    {
        let mapped = crate::library::place_episodes(tx, series, &links, &ranges).await?;
        // Resolve identity after TheXEM has placed files in their final slots.
        // A verified TVDB episode ID takes precedence over a positional stub.
        let aired::Stated {
            bindings: verified,
            released,
            proof,
        } = aired::extend(tx, series, &language, &links).await?;
        let confirmed: BTreeSet<_> = verified.iter().map(|b| b.local_id).collect();
        let named: BTreeSet<_> = verified.iter().map(|b| b.entity_id).collect();
        // A match by number neither moves a file that states its episode nor
        // takes an episode that another file states.
        bindings.retain(|b| {
            !confirmed.contains(&b.local_id)
                && !named.contains(&b.entity_id)
                && !proof.refuses(b.local_id, b.entity_id)
        });
        let mapped: Vec<_> = mapped
            .into_iter()
            .filter(|row| {
                !confirmed.contains(&row.0)
                    && !named.contains(&row.2)
                    && !proof.refuses(row.0, row.2)
                    && allowed(row.0, row.2)
            })
            .collect();
        let (local_ids, provider_ids): (Vec<_>, Vec<_>) = mapped
            .iter()
            .map(|row| (row.0, row.2))
            .chain(verified.iter().map(|b| (b.local_id, b.entity_id)))
            // No record has the nil ID, so these lose the one they hold.
            .chain(released.iter().map(|&id| (id, Uuid::nil())))
            .unzip();
        bindings.extend(verified);
        // Only supersede automatic bindings when a published split changes.
        let stale: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE entity_metadata m SET provider_entity_key=NULL,document_key=NULL,
                 match_state='no_match',refreshed_at=NULL,refresh_request_key=NULL,next_retry_at=NULL,
                 lookup_request_key=NULL
             FROM unnest($1::uuid[],$2::uuid[]) x(id,provider)
             WHERE m.entity_id=x.id AND m.match_state='ready' AND m.provider_entity_key<>x.provider
               AND m.review_choice_key IS NULL AND m.dismissed_fingerprint IS NULL
               AND m.refresh_request_key IS NULL AND m.season_order IS NULL
             RETURNING m.entity_id",
        ).bind(local_ids).bind(provider_ids).fetch_all(&mut **tx).await?;
        for id in stale {
            snapshots::clear_projection(tx, id).await?;
        }
        for (local_id, title, entity_id) in mapped {
            bindings.push(Binding {
                local_id,
                title,
                entity_id,
                language: language.clone(),
                confirms_artist: false,
                preview: Vec::new(),
            });
        }
        // A season already in the scanner's layout may also be a target.
        bindings.sort_by_key(|binding| binding.local_id);
        bindings.dedup_by_key(|binding| binding.local_id);
    }
    let (mut locals, mut titles, mut providers, mut languages) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut preview_ids, mut keys, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for binding in bindings {
        if !allowed(binding.local_id, binding.entity_id) {
            continue;
        }
        for (key, value) in binding.preview {
            preview_ids.push(binding.local_id);
            keys.push(key);
            values.push(value);
        }
        locals.push(binding.local_id);
        titles.push(binding.title);
        providers.push(binding.entity_id);
        languages.push(binding.language);
    }
    if locals.is_empty() {
        if let Some(guard) = &guard {
            guard.follow_episodes(tx).await?;
        }
        return Ok(0);
    }
    let bound: Vec<Uuid> = sqlx::query_scalar("INSERT INTO entity_metadata AS m(entity_id,provider_entity_key,language,match_state,next_retry_at)
        SELECT e.id,x.provider,x.language,'ready',now()
        FROM unnest($1::uuid[],$2::text[],$3::uuid[],$4::text[]) x(id,title,provider,language)
        JOIN entities e ON e.id=x.id AND e.title=x.title AND e.available ORDER BY e.id
        ON CONFLICT(entity_id) DO UPDATE SET provider_entity_key=excluded.provider_entity_key,
           language=excluded.language,match_state='ready',next_retry_at=now(),last_error=NULL,attempts=0
        WHERE (m.match_state='no_match'
            OR (m.match_state='needs_review' AND m.lookup_request_key=m.acoustid_receipt))
          AND m.provider_entity_key IS NULL AND m.dismissed_fingerprint IS NULL
          AND m.review_choice_key IS NULL
        RETURNING entity_id")
        .bind(locals).bind(titles).bind(providers).bind(languages).fetch_all(&mut **tx).await?;
    // Only the rows actually bound in this transaction can receive a preview.
    // The full episode projection replaces these provider ordinals later.
    if !preview_ids.is_empty() && !bound.is_empty() {
        // A season can supply stills long after the library walk passed these
        // episodes. Publish their change with the preview, before a full read.
        sqlx::query("WITH added AS (
            INSERT INTO entities_details(entity_id,key,ordinal,value)
            SELECT p.id,p.key,$4,p.value FROM unnest($1::uuid[],$2::text[],$3::text[]) p(id,key,value)
            WHERE p.id=ANY($5) AND NOT EXISTS (SELECT FROM entities_details d
                WHERE d.entity_id=p.id AND d.key=p.key AND (d.ordinal<$6 OR d.ordinal>=$4))
              AND NOT EXISTS (SELECT FROM entity_overrides o WHERE o.entity_id=p.id AND o.key=p.key)
            ON CONFLICT DO NOTHING RETURNING entity_id)
            UPDATE entities SET changed_at=clock_timestamp() WHERE id IN (SELECT entity_id FROM added)")
            .bind(preview_ids).bind(keys).bind(values).bind(PROVIDER_ORDINAL).bind(&bound).bind(NFO_ORDINAL)
            .execute(&mut **tx).await?;
        drop_superseded_nfo(tx, &bound).await?;
    }
    if let Some(guard) = &guard {
        guard.follow_episodes(tx).await?;
    }
    Ok(bound.len() as u64)
}
