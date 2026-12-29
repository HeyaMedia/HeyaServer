//! Browse music by contributor and by work. Neither needs a local artist.
//!
//! A person or work with a MusicBrainz ID is identified by it. Without one, a
//! person is their lowercase name and a work is its lowercase title with its
//! composers. Such a name counts under an ID when the visible credits give it
//! exactly one. A key with that name then finds the ID.
use super::{ApiError, music_detail::MusicRole};
use axum::http::StatusCode;
pub const ROLES: [MusicRole; 13] = [
    MusicRole::Composer,
    MusicRole::Lyricist,
    MusicRole::Conductor,
    MusicRole::Orchestra,
    MusicRole::Ensemble,
    MusicRole::Performer,
    MusicRole::Producer,
    MusicRole::Engineer,
    MusicRole::Mixer,
    MusicRole::Remixer,
    MusicRole::Arranger,
    MusicRole::Featured,
    MusicRole::Other,
];

/// Lets a lookup by name or ID use the indexes, which all start with the role.
#[macro_export]
macro_rules! any_role {
    () => {
        "role=ANY('{composer,lyricist,conductor,orchestra,ensemble,performer,producer,engineer,mixer,remixer,arranger,featured,other}'::text[])"
    };
}

/// The credits on available tracks and albums in the libraries of account `$1`.
/// PostgreSQL pushes the conditions of each use into the indexes.
#[macro_export]
macro_rules! credit {
    () => {
        $crate::credit!("JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1")
    };
    ($access:literal) => {
        concat!(
            "credit AS NOT MATERIALIZED (
            SELECT c.entity_id,c.role,c.name,lower(btrim(c.name)) AS folded,e.library_id,
                c.musicbrainz_key AS own,
                coalesce(c.musicbrainz_key,",
            $crate::derived_id!(
                "e.library_id",
                "coalesce(al.id,e.id)",
                "coalesce(al.parent_id,e.parent_id)",
                "lower(btrim(c.name))",
                "c.artist_id"
            ),
            ") AS mbid,c.artist_id,
                CASE WHEN e.kind='track' THEN e.id END AS track_id,
                CASE WHEN e.kind='track' THEN al.id ELSE e.id END AS album_id
            FROM music_contributors c
            JOIN entities e ON e.id=c.entity_id AND e.available
            ",
            $access,
            "
            JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
            LEFT JOIN entities al ON e.kind='track' AND al.id=e.parent_id AND al.available
            WHERE e.kind='album' OR (e.kind='track' AND al.id IS NOT NULL))"
        )
    };
}

/// The credits of one person, by ID `$2` or by name `$3`.
#[macro_export]
macro_rules! person {
    () => {
        concat!(
            "WITH ",
            $crate::credit!(),
            ",
            wanted AS (
                SELECT folded,count(DISTINCT mbid) AS mbids FROM credit
                WHERE ",
            $crate::any_role!(),
            " AND folded IN (
                    SELECT $3::text UNION
                    SELECT folded FROM credit WHERE ",
            $crate::any_role!(),
            " AND own=$2)
                GROUP BY folded),
            mine AS MATERIALIZED (
                SELECT credit.* FROM credit JOIN wanted USING(folded)
                WHERE ",
            $crate::any_role!(),
            " AND credit.mbid=$2
                UNION ALL
                SELECT credit.* FROM credit JOIN wanted USING(folded)
                WHERE ",
            $crate::any_role!(),
            " AND credit.mbid IS NULL AND (wanted.mbids=1)=($2::uuid IS NOT NULL))"
        )
    };
}

/// An artist the account can see. A different MusicBrainz ID rejects the link.
#[macro_export]
macro_rules! visible_artist {
    ($link:literal, $mbid:literal) => {
        concat!(
            "JOIN entities a ON a.id=",
            $link,
            " AND a.available AND a.kind='artist'
             JOIN library_access ag ON ag.library_id=a.library_id AND ag.account_id=$1
             JOIN libraries al ON al.id=a.library_id AND al.removed_at IS NULL
             AND NOT EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=a.id
                 AND d.key='musicbrainz' AND lower(d.value)<>",
            $mbid,
            "::text)"
        )
    };
}

/// The steps of `works!` that follow its `credit` and `work`.
#[macro_export]
macro_rules! works_from {
    () => {
        concat!(
            "
            own AS MATERIALIZED (
                SELECT entity_id AS track_id,library_id,folded,name,mbid FROM credit
                WHERE role='composer' AND entity_id IN (SELECT track_id FROM work)),
            borrowed AS (
                SELECT w.track_id,c.library_id,c.folded,c.name,c.mbid
                FROM (SELECT DISTINCT track_id,album_id FROM work) w
                JOIN credit c ON c.entity_id=w.album_id AND c.role='composer'
                WHERE NOT EXISTS (SELECT FROM own WHERE own.track_id=w.track_id)),
            composer AS MATERIALIZED (SELECT * FROM own UNION ALL SELECT * FROM borrowed),
            alias AS (
                SELECT library_id,folded,min(mbid::text)::uuid AS mbid FROM credit
                WHERE ",
            $crate::any_role!(),
            " AND mbid IS NOT NULL
                    AND folded IN (SELECT folded FROM composer WHERE mbid IS NULL)
                GROUP BY library_id,folded HAVING count(DISTINCT mbid)=1),
            composed AS MATERIALIZED (
                SELECT c.track_id,c.library_id,c.name,
                    coalesce('mbid:'||coalesce(c.mbid,a.mbid)::text,'name:'||c.folded) AS key
                FROM composer c LEFT JOIN alias a ON c.mbid IS NULL
                    AND a.library_id=c.library_id AND a.folded=c.folded),
            sets AS (
                SELECT track_id,array_agg(DISTINCT key ORDER BY key) AS keys
                FROM composed GROUP BY track_id),
            credited AS MATERIALIZED (
                SELECT work.*,coalesce(sets.keys,'{}') AS keys
                FROM work LEFT JOIN sets USING(track_id)),
            same AS (
                SELECT library_id,folded,keys,min(mbid::text)::uuid AS mbid FROM credited
                WHERE mbid IS NOT NULL AND folded IS NOT NULL
                GROUP BY library_id,folded,keys HAVING count(DISTINCT mbid)=1),
            identified AS MATERIALIZED (
                SELECT r.track_id,r.album_id,r.title,r.folded,r.movement,r.number,r.priority,r.ordinal,
                    r.keys,coalesce(r.mbid,s.mbid) AS mbid,
                    coalesce('mbid:'||coalesce(r.mbid,s.mbid)::text,
                        'name:'||(jsonb_build_array(r.folded)||to_jsonb(r.keys))::text) AS key
                FROM credited r
                LEFT JOIN same s ON r.mbid IS NULL AND s.library_id=r.library_id
                    AND s.folded=r.folded AND s.keys=r.keys
                WHERE r.mbid IS NOT NULL OR r.folded IS NOT NULL),
            names AS (
                SELECT library_id,key,mode() WITHIN GROUP (ORDER BY name) AS name FROM composed
                GROUP BY library_id,key)"
        )
    };
}

/// Visible work credits matching `$filter`, each with its identity and the
/// keys of the track's composers. A track without composers takes its album's.
#[macro_export]
macro_rules! works {
    ($filter:literal) => {
        $crate::works!($filter, "JOIN library_access g ON g.library_id=e.library_id AND g.account_id=$1")
    };
    ($filter:literal, $access:literal) => {
        concat!(
            "WITH ",
            $crate::credit!($access),
            ",
            work AS MATERIALIZED (
                SELECT w.entity_id AS track_id,al.id AS album_id,e.library_id,
                    w.musicbrainz_key AS mbid,
                    nullif(btrim(w.title),'') AS title,lower(nullif(btrim(w.title),'')) AS folded,
                    nullif(btrim(w.movement),'') AS movement,w.movement_number AS number,
                    CASE w.source WHEN 'user' THEN 0 WHEN 'local' THEN 1 ELSE 2 END AS priority,
                    w.ordinal
                FROM music_works w
                JOIN entities e ON e.id=w.entity_id AND e.available
                ", $access, "
                JOIN libraries l ON l.id=e.library_id AND l.removed_at IS NULL
                JOIN entities al ON al.id=e.parent_id AND al.available
                WHERE ",
            $filter,
            "),
            ",
            $crate::works_from!()
        )
    };
}

pub(crate) mod lists;
mod names;

fn invalid() -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, "invalid_input")
}

pub fn role(name: &str) -> Result<MusicRole, ApiError> {
    ROLES
        .into_iter()
        .find(|role| serde_json::to_value(role).is_ok_and(|value| value == name))
        .ok_or_else(invalid)
}
