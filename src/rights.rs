//! What an account may do. This module alone reads the rights of accounts:
//! handlers and queries ask it. `library_access` stays the only truth about
//! which libraries an account can open.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// The rights of one account, as one value. Every set of routes takes the
/// same one.
#[derive(Clone, Debug, sqlx::FromRow)]
pub(crate) struct Rights {
    pub account: Uuid,
    pub admin: bool,
    /// The libraries that the account can open.
    pub libraries: Vec<Uuid>,
    #[sqlx(flatten)]
    pub permissions: Permissions,
    #[sqlx(flatten)]
    pub limits: Limits,
    #[sqlx(flatten)]
    pub age: Age,
    /// Devices that can play at once. None is no limit.
    pub max_streams: Option<i32>,
    /// What also holds for players outside the home networks.
    #[sqlx(flatten)]
    outside: Outside,
    /// The request came from there, and `limits` are those of `outside` too.
    #[sqlx(skip)]
    pub from_outside: bool,
}

impl Rights {
    /// An account that may do nothing.
    #[cfg(test)]
    pub(crate) fn nothing() -> Self {
        Self {
            account: Uuid::nil(),
            admin: false,
            libraries: Vec::new(),
            permissions: Permissions {
                may_download: false,
                may_edit_metadata: false,
                may_see_activity: false,
                may_translate: false,
                may_fetch_subtitles: false,
                may_share_playing: false,
                may_use_ai: false,
                may_use_mcp: false,
                may_request: false,
            },
            limits: Limits::NONE,
            age: Age::default(),
            max_streams: None,
            outside: Outside::default(),
            from_outside: false,
        }
    }

    /// The rights for a request from outside the home networks, or from home.
    pub(crate) fn seen_from(mut self, outside: bool) -> Self {
        if outside && !self.from_outside {
            self.from_outside = true;
            self.limits = self.limits.within(&self.outside);
        }
        self
    }
}

/// Limits for players outside the home networks. The limits that hold
/// everywhere count there too. For the server null is no limit. For an account
/// null is what the server has, and 0 is no limit.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    sqlx::FromRow,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub(crate) struct Outside {
    /// Players of one account at the same time, 1 to 100.
    #[sqlx(rename = "outside_max_streams")]
    #[schemars(range(min = 0, max = 100))]
    pub max_streams: Option<i32>,
    /// 144 to 8640.
    #[sqlx(rename = "outside_max_video_height")]
    #[schemars(range(min = 0, max = 8640))]
    pub max_video_height: Option<i32>,
    /// 500 to 200000.
    #[sqlx(rename = "outside_max_video_kbps")]
    #[schemars(range(min = 0, max = 200000))]
    pub max_video_kbps: Option<i32>,
    /// 128 to 10000.
    #[sqlx(rename = "outside_max_music_kbps")]
    #[schemars(range(min = 0, max = 10000))]
    pub max_music_kbps: Option<i32>,
}

impl Outside {
    /// `zero` is whether 0 can stand for no limit.
    pub(crate) fn valid(&self, zero: bool) -> bool {
        let within = |value: Option<i32>, least, most| {
            value.is_none_or(|value| zero && value == 0 || (least..=most).contains(&value))
        };
        within(self.max_streams, 1, 100)
            && within(self.max_video_height, 144, 8640)
            && within(self.max_video_kbps, 500, 200_000)
            && within(self.max_music_kbps, 128, 10_000)
    }

    /// Whether anything that was allowed before is not allowed now. Both are
    /// what counts in the end, without a 0.
    fn stricter_than(&self, old: &Self) -> bool {
        let lower = |new: Option<i32>, old: Option<i32>| {
            new.is_some_and(|new| old.is_none_or(|old| new < old))
        };
        lower(self.max_streams, old.max_streams)
            || lower(self.max_video_height, old.max_video_height)
            || lower(self.max_video_kbps, old.max_video_kbps)
            || lower(self.max_music_kbps, old.max_music_kbps)
    }
}

tokio::task_local! {
    static OUTSIDE: bool;
}

/// Answer a request that comes from outside the home networks, or from home.
/// Every sign-in that is looked up meanwhile has the rights for that place.
pub(crate) async fn asked_from<F: std::future::Future>(outside: bool, work: F) -> F::Output {
    OUTSIDE.scope(outside, work).await
}

fn is_outside() -> bool {
    OUTSIDE.try_with(|outside| *outside).unwrap_or(false)
}

/// The best that an account may receive. None is no limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub(crate) struct Limits {
    /// As in "1080p": a picture of 1080 rows, or one as wide as that allows.
    pub max_video_height: Option<i32>,
    pub max_video_kbps: Option<i32>,
    pub max_music_kbps: Option<i32>,
    pub may_convert_video: bool,
}

impl Limits {
    pub(crate) const NONE: Self = Self {
        max_video_height: None,
        max_video_kbps: None,
        max_music_kbps: None,
        may_convert_video: true,
    };

    /// The stricter of these and the limits outside.
    fn within(self, outside: &Outside) -> Self {
        let lower = |a: Option<i32>, b: Option<i32>| a.into_iter().chain(b).min();
        Self {
            max_video_height: lower(self.max_video_height, outside.max_video_height),
            max_video_kbps: lower(self.max_video_kbps, outside.max_video_kbps),
            max_music_kbps: lower(self.max_music_kbps, outside.max_music_kbps),
            may_convert_video: self.may_convert_video,
        }
    }

    /// The bitrate of the smaller copy of a song that fits the music limit.
    /// None without a limit, or when no copy is small enough.
    pub(crate) fn music_copy(&self) -> Option<u32> {
        let most = u32::try_from(self.max_music_kbps?).ok()?;
        [320, 256, 192, 128].into_iter().find(|kbps| *kbps <= most)
    }

    /// The longer and the shorter side of the largest picture.
    pub(crate) fn picture(&self) -> Option<(u32, u32)> {
        let rows = u32::try_from(self.max_video_height?).ok()?;
        Some((rows.saturating_mul(16).div_ceil(9), rows))
    }

    /// Whether the original file is within these limits, from its stored
    /// facts. A file whose size or rate is not known is not.
    pub(crate) fn allows_original(&self, probe: &Value) -> bool {
        let bitrate_bound = |streams_video: bool| {
            if streams_video {
                self.max_video_kbps
            } else {
                self.max_music_kbps
            }
        };
        if self.max_video_height.is_none()
            && self.max_video_kbps.is_none()
            && self.max_music_kbps.is_none()
        {
            return true;
        }
        let Some(streams) = probe["streams"].as_array() else {
            return false;
        };
        let video = streams
            .iter()
            .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1);
        if let (Some(video), Some((long, short))) = (video, self.picture()) {
            let side = |key: &str| video[key].as_u64().filter(|side| *side > 0);
            let Some((width, height)) = side("width").zip(side("height")) else {
                return false;
            };
            if width.max(height) > u64::from(long) || width.min(height) > u64::from(short) {
                return false;
            }
        }
        let Some(most) = bitrate_bound(video.is_some()) else {
            return true;
        };
        let rate = |bits: &Value| {
            bits.as_u64()
                .or_else(|| bits.as_str().and_then(|bits| bits.parse().ok()))
        };
        // A song is judged by its sound: the cover beside it is not played.
        let sound = streams
            .iter()
            .find(|s| s["codec_type"] == "audio")
            .filter(|_| video.is_none())
            .and_then(|s| rate(&s["bit_rate"]));
        sound
            .or_else(|| rate(&probe["format"]["bit_rate"]))
            .is_some_and(|bits| bits.div_ceil(1000) <= u64::try_from(most).unwrap_or_default())
    }
}

/// The columns of [`Outside`] as they count for an account, for a query over
/// `accounts a`. An administrator has none.
macro_rules! outside_columns {
    () => {
        "CASE WHEN NOT a.is_admin THEN nullif(coalesce(a.outside_max_streams,
             (SELECT o.max_streams FROM stream_limits o)),0) END AS outside_max_streams,
         CASE WHEN NOT a.is_admin THEN nullif(coalesce(a.outside_max_video_height,
             (SELECT o.max_video_height FROM stream_limits o)),0) END AS outside_max_video_height,
         CASE WHEN NOT a.is_admin THEN nullif(coalesce(a.outside_max_video_kbps,
             (SELECT o.max_video_kbps FROM stream_limits o)),0) END AS outside_max_video_kbps,
         CASE WHEN NOT a.is_admin THEN nullif(coalesce(a.outside_max_music_kbps,
             (SELECT o.max_music_kbps FROM stream_limits o)),0) END AS outside_max_music_kbps"
    };
}

/// The columns of [`Rights`], for a query over `accounts a`.
macro_rules! columns {
    () => {
        concat!(outside_columns!(), ",", account_columns!())
    };
}

macro_rules! account_columns {
    () => {
        "a.id AS account,a.is_admin AS admin,a.max_video_height,a.max_video_kbps,a.max_music_kbps,
         a.may_convert_video,a.max_streams,a.may_download,a.max_age,a.show_unrated,
         (a.is_admin OR a.may_edit_metadata) AS may_edit_metadata,
         (a.is_admin OR a.may_see_activity) AS may_see_activity,
         (a.is_admin OR a.may_translate) AS may_translate,
         (a.is_admin OR a.may_fetch_subtitles) AS may_fetch_subtitles,
         (a.is_admin OR a.may_use_ai) AS may_use_ai,
         (a.is_admin OR coalesce(a.may_share_playing,a.max_age IS NULL)) AS may_share_playing,
         (a.is_admin OR a.may_use_mcp) AS may_use_mcp,
         (a.is_admin OR a.may_request) AS may_request,
         ARRAY(SELECT g.library_id FROM library_access g
               JOIN libraries l ON l.id=g.library_id AND l.removed_at IS NULL
               WHERE g.account_id=a.id ORDER BY g.library_id) AS libraries"
    };
}

/// The oldest audience whose films and shows an account may see. Books carry no
/// rating, and the limit does not apply to them. Of podcasts it closes the
/// explicit ones, and below 18 the explicit songs: see `http::below_18`.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    sqlx::FromRow,
    serde::Deserialize,
    serde::Serialize,
    schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub(crate) struct Age {
    /// Years, 0 to 21. Null or left out is no limit.
    pub max_age: Option<i16>,
    /// Whether an account with a limit also sees titles without a rating.
    #[serde(default)]
    pub show_unrated: bool,
}

impl Age {
    /// Whether explicit songs are left out.
    pub(crate) fn below_18(&self) -> bool {
        self.max_age.is_some_and(|age| age < 18)
    }

    /// Whether a title that no library holds is left out. It has no rating, so
    /// it counts as unrated.
    pub(crate) fn hides_unheld(&self) -> bool {
        self.max_age.is_some() && !self.show_unrated
    }

    pub(crate) fn valid(&self) -> bool {
        self.max_age.is_none_or(|age| (0..=21).contains(&age))
    }

    /// The same condition as [`age_open`] for a query that is put together,
    /// with the values in it. Nothing for an account without a limit, so that
    /// its queries are not changed at all. `item` is the alias of the row in
    /// `entities`.
    pub(crate) fn condition(&self, item: &str) -> String {
        match self.max_age {
            None => String::new(),
            Some(max) => {
                let unrated = if self.show_unrated { 0 } else { i16::MAX };
                format!(" AND coalesce({item}.min_age,{unrated})<={max} ")
            }
        }
    }

    /// Whether something that was open before may be closed now.
    fn stricter_than(&self, old: &Self) -> bool {
        match (self.max_age, old.max_age) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some(new), Some(before)) => new < before || (old.show_unrated && !self.show_unrated),
        }
    }
}

/// The condition that keeps a list to the films and shows that the age limit of
/// an account lets through, for a query with the account as a parameter.
/// `item` is the alias of the row in `entities`. It starts with `AND`.
macro_rules! age_open {
    ($item:literal, $account:literal) => {
        concat!(
            " AND coalesce(",
            $item,
            ".min_age,(SELECT age_unrated(",
            $account,
            ")))<=(SELECT age_ceiling(",
            $account,
            ")) "
        )
    };
}
pub(crate) use age_open;

/// The condition that an account has a list: its own, or a playlist that its
/// owner shares with it. `l` is the alias of the row in `lists`.
macro_rules! list_open {
    ($account:literal) => {
        concat!(
            " (l.account_id=",
            $account,
            " OR EXISTS (SELECT FROM list_members p WHERE p.list_id=l.id AND p.account_id=",
            $account,
            ")) "
        )
    };
}
pub(crate) use list_open;

/// A film or show as a metadata provider names it, with every ID that the name
/// carries.
#[derive(Default)]
pub(crate) struct Named {
    /// The provider's record.
    pub record: Option<Uuid>,
    /// The numbers of other sources: whether it is a film's, the source and the
    /// number. Sources number films and shows separately.
    ids: Vec<(bool, String, String)>,
}

impl Named {
    pub(crate) fn tmdb(film: bool, number: u64, record: Option<Uuid>) -> Self {
        Self {
            record,
            ids: vec![(film, "tmdb".into(), number.to_string())],
        }
    }

    /// A title of which only the provider's record is known, if any.
    pub(crate) fn record(record: Option<Uuid>) -> Self {
        Self {
            record,
            ids: Vec::new(),
        }
    }

    /// Add an ID written as `source:kind:number`. Anything else adds nothing.
    pub(crate) fn add(&mut self, reference: &str) {
        let mut parts = reference.splitn(3, ':');
        let (Some(source), Some(kind), Some(number)) = (parts.next(), parts.next(), parts.next())
        else {
            return;
        };
        // An anime can be either.
        for film in [true, false] {
            if kind == "anime" || film == (kind == "movie") {
                self.ids.push((film, source.into(), number.into()));
            }
        }
    }
}

impl Age {
    /// Which of these titles the limit keeps back from an account that holds no
    /// open copy of them, by name and by picture. Every list of provider titles
    /// and every poster of one asks here. A title is rated when any library of
    /// the server has it, also one that the account cannot open, and the highest
    /// rating of any of its IDs counts.
    pub(crate) async fn keeps_back(
        &self,
        pool: &PgPool,
        titles: &[Named],
    ) -> sqlx::Result<Vec<bool>> {
        let Some(max) = self.max_age.filter(|_| !self.hides_unheld()) else {
            return Ok(vec![self.hides_unheld(); titles.len()]);
        };
        let records: Vec<Uuid> = titles.iter().filter_map(|title| title.record).collect();
        let numbers = |wanted: fn(&str) -> bool| -> Vec<String> {
            titles
                .iter()
                .flat_map(|title| &title.ids)
                .filter(|(_, source, _)| wanted(source))
                .map(|(_, _, number)| number.clone())
                .collect()
        };
        // TMDB and IMDb numbers have an index of their own, which the query
        // must name to use it.
        let closed: Vec<(Option<bool>, String, String)> = sqlx::query_as(
            "SELECT NULL::boolean,'record',m.provider_entity_key::text
             FROM entity_metadata m JOIN entities e ON e.id=m.entity_id
             WHERE m.provider_entity_key=ANY($2) AND e.min_age>$1
             UNION ALL
             SELECT e.kind='movie',d.key,d.value FROM entities_details d
             JOIN entities e ON e.id=d.entity_id AND e.kind IN ('movie','series')
             WHERE d.key='tmdb' AND d.value=ANY($3) AND octet_length(d.value)<=2500 AND e.min_age>$1
             UNION ALL
             SELECT e.kind='movie',d.key,d.value FROM entities_details d
             JOIN entities e ON e.id=d.entity_id AND e.kind IN ('movie','series')
             WHERE d.key='imdb' AND d.value=ANY($4) AND octet_length(d.value)<=2500 AND e.min_age>$1
             UNION ALL
             SELECT e.kind='movie',d.key,d.value FROM entities_details d
             JOIN entities e ON e.id=d.entity_id AND e.kind IN ('movie','series')
             WHERE d.key IN ('tvdb','tvmaze','anidb','anilist','mal') AND d.value=ANY($5)
               AND octet_length(d.value)<=2500 AND e.min_age>$1",
        )
        .bind(max)
        .bind(records)
        .bind(numbers(|source| source == "tmdb"))
        .bind(numbers(|source| source == "imdb"))
        .bind(numbers(|source| !matches!(source, "tmdb" | "imdb")))
        .fetch_all(pool)
        .await?;
        let closed: std::collections::HashSet<_> = closed.into_iter().collect();
        Ok(titles
            .iter()
            .map(|title| {
                title.record.is_some_and(|record| {
                    closed.contains(&(None, "record".into(), record.to_string()))
                }) || title.ids.iter().any(|(film, source, number)| {
                    closed.contains(&(Some(*film), source.clone(), number.clone()))
                })
            })
            .collect())
    }
}

/// Whether the age limit of the account lets it have this file.
pub(crate) async fn file_allowed(
    conn: impl sqlx::PgExecutor<'_>,
    rights: &Rights,
    file: Uuid,
) -> sqlx::Result<bool> {
    if rights.age.max_age.is_none() {
        return Ok(true);
    }
    sqlx::query_scalar("SELECT age_allows_file($1,$2)")
        .bind(rights.account)
        .bind(file)
        .fetch_one(conn)
        .await
}

/// Store the age limit. A stricter one ends the running streams.
pub(crate) async fn set_age(conn: &mut PgConnection, account: Uuid, new: Age) -> sqlx::Result<()> {
    let old: Age =
        sqlx::query_as("SELECT max_age,show_unrated FROM accounts WHERE id=$1 FOR UPDATE")
            .bind(account)
            .fetch_one(&mut *conn)
            .await?;
    sqlx::query("UPDATE accounts SET max_age=$2,show_unrated=$3 WHERE id=$1")
        .bind(account)
        .bind(new.max_age)
        .bind(new.show_unrated)
        .execute(&mut *conn)
        .await?;
    if new.below_18() {
        crate::http::note_below_18();
    }
    if new.stricter_than(&old) {
        sqlx::query("DELETE FROM playback_sessions WHERE account_id=$1")
            .bind(account)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// The rights of an account that did not come through [`bearer`]. None when it
/// is disabled or gone.
#[allow(dead_code)]
pub(crate) async fn of(
    conn: impl sqlx::PgExecutor<'_>,
    account: Uuid,
) -> sqlx::Result<Option<Rights>> {
    sqlx::query_as(concat!(
        "SELECT ",
        columns!(),
        " FROM accounts a WHERE a.id=$1 AND NOT a.disabled"
    ))
    .bind(account)
    .fetch_optional(conn)
    .await
}

/// Whether the account may have this file as it is: for downloads and for
/// players that take the original. Ask after checking that the file is open to
/// the account at all.
pub(crate) async fn original_allowed(
    pool: &PgPool,
    rights: &Rights,
    file: Uuid,
) -> anyhow::Result<bool> {
    if rights.limits == Limits::NONE {
        return Ok(true);
    }
    let mut conn = pool.acquire().await?;
    original_allowed_on(&mut conn, rights, file).await
}

/// The same, on a connection that the caller already holds.
pub(crate) async fn original_allowed_on(
    conn: &mut PgConnection,
    rights: &Rights,
    file: Uuid,
) -> anyhow::Result<bool> {
    // Books are neither pictures in motion nor sound.
    if rights.limits == Limits::NONE || is_book(conn, file).await? {
        return Ok(true);
    }
    let facts = crate::library::inventory::facts::load(conn, &[file]).await?;
    Ok(facts
        .get(&file)
        .is_some_and(|facts| rights.limits.allows_original(&facts.probe)))
}

async fn is_book(conn: &mut PgConnection, file: Uuid) -> sqlx::Result<bool> {
    let book: Option<bool> = sqlx::query_scalar(
        "SELECT l.kind::text='books' FROM library_files f
         JOIN library_paths p ON p.id=f.library_path_id JOIN libraries l ON l.id=p.library_id
         WHERE f.id=$1",
    )
    .bind(file)
    .fetch_optional(conn)
    .await?;
    Ok(book == Some(true))
}

/// What an account may do besides playing. An administrator may do all of it.
#[derive(Clone, Copy, Debug, sqlx::FromRow, serde::Serialize, schemars::JsonSchema)]
pub(crate) struct Permissions {
    /// Download files and keep songs on a device.
    pub may_download: bool,
    /// Correct the fields and pictures of items in its libraries.
    pub may_edit_metadata: bool,
    /// See what others play and have started.
    pub may_see_activity: bool,
    /// Have lyrics translated by the services that the server is set up for.
    pub may_translate: bool,
    /// Download subtitles from OpenSubtitles.
    pub may_fetch_subtitles: bool,
    /// Show others outside this server what it plays, as in Discord. Off for an
    /// account with an age limit until an administrator turns it on.
    pub may_share_playing: bool,
    /// Use what asks an AI provider, which costs the owner of the server money.
    pub may_use_ai: bool,
    /// Let AI apps use the server through MCP with its personal tokens.
    pub may_use_mcp: bool,
    /// Request titles that the libraries lack.
    pub may_request: bool,
}

/// What an administrator sets of [`Permissions`].
#[derive(Clone, Copy, Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SetPermissions {
    pub may_download: bool,
    pub may_edit_metadata: bool,
    pub may_see_activity: bool,
    pub may_translate: bool,
    pub may_fetch_subtitles: bool,
    /// Left out, it stays as it is.
    pub may_share_playing: Option<bool>,
    /// Left out, it stays as it is.
    pub may_use_ai: Option<bool>,
    /// Left out, it stays as it is.
    pub may_use_mcp: Option<bool>,
    /// Left out, it stays as it is.
    pub may_request: Option<bool>,
}

pub(crate) async fn set_permissions(
    conn: &mut PgConnection,
    account: Uuid,
    permissions: SetPermissions,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET may_download=$2,may_edit_metadata=$3,may_see_activity=$4,
             may_translate=$5,may_fetch_subtitles=$6,
             may_use_ai=coalesce($7,may_use_ai),may_use_mcp=coalesce($8,may_use_mcp),
             may_request=coalesce($9,may_request) WHERE id=$1",
    )
    .bind(account)
    .bind(permissions.may_download)
    .bind(permissions.may_edit_metadata)
    .bind(permissions.may_see_activity)
    .bind(permissions.may_translate)
    .bind(permissions.may_fetch_subtitles)
    .bind(permissions.may_use_ai)
    .bind(permissions.may_use_mcp)
    .bind(permissions.may_request)
    .execute(conn)
    .await?;
    Ok(())
}

/// Save the choice whether an account may share what it plays. Call it before
/// the age limit changes; `limited` is whether there is one afterwards. Clients
/// send all permissions back, so a value as it was is no choice, and a new
/// limit then turns sharing off.
pub(crate) async fn choose_sharing(
    conn: &mut PgConnection,
    account: Uuid,
    share: bool,
    limited: bool,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE accounts SET may_share_playing=nullif($2,NOT $3)
         WHERE id=$1 AND coalesce(may_share_playing,max_age IS NULL)<>$2",
    )
    .bind(account)
    .bind(share)
    .bind(limited)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether the account may take this file away. A book is read through the same
/// route, and reading is not downloading.
pub(crate) async fn download_allowed(
    pool: &PgPool,
    rights: &Rights,
    file: Uuid,
) -> sqlx::Result<bool> {
    if rights.permissions.may_download {
        return Ok(true);
    }
    let mut conn = pool.acquire().await?;
    is_book(&mut conn, file).await
}

/// Whether the account may edit this item: any item as an administrator,
/// otherwise one in a library that it can open.
pub(crate) async fn may_edit(pool: &PgPool, rights: &Rights, item: Uuid) -> sqlx::Result<bool> {
    if rights.admin {
        return Ok(true);
    }
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT FROM entities WHERE id=$1 AND available AND library_id=ANY($2))",
    )
    .bind(item)
    .bind(&rights.libraries)
    .fetch_one(pool)
    .await
}

/// A sign-in or API token that still opens the server.
#[derive(sqlx::FromRow)]
pub(crate) struct Bearer {
    pub session: Uuid,
    pub username: String,
    /// The token is a personal API token, not a sign-in.
    pub api_token: bool,
    /// The token may read and change nothing.
    pub read_only: bool,
    #[sqlx(flatten)]
    pub rights: Rights,
}

impl Bearer {
    /// With the rights for where the request comes from.
    fn here(mut self) -> Self {
        self.rights = self.rights.seen_from(is_outside());
        self
    }
}

macro_rules! living_sign_in {
    () => {
        concat!(
            "SELECT s.id AS session,a.username,s.api_token,s.read_only,",
            columns!(),
            " FROM account_sessions s JOIN accounts a ON a.id=s.account_id
            WHERE s.token_hash=$1 AND NOT a.disabled AND s.revoked_at IS NULL
              AND s.expires_at>now()"
        )
    };
}

/// The same answer as `bearer`, for a request that did not show the token
/// itself. It does not count as use, so it never keeps a sign-in alive.
pub(crate) async fn bearer_unused(pool: &PgPool, digest: &[u8]) -> sqlx::Result<Option<Bearer>> {
    let found: Option<Bearer> = sqlx::query_as(living_sign_in!())
        .bind(digest)
        .fetch_optional(pool)
        .await?;
    Ok(found.map(Bearer::here))
}

/// The sign-in behind a token digest, and record that it was used. None when
/// it was revoked, has expired or its account is disabled. An API token never
/// has more rights than its account.
pub(crate) async fn bearer(pool: &PgPool, digest: &[u8]) -> sqlx::Result<Option<Bearer>> {
    let found: Option<Bearer> = sqlx::query_as(concat!(
        "WITH active AS (
            ",
        living_sign_in!(),
        "
         ), seen AS (
            -- A sign-in that is used stays: 30 days ahead, 90 for an app of
            -- a compatible API, a year after it began at the most. The end
            -- moves once a day. An API token keeps its own.
            UPDATE account_sessions s SET last_seen_at=now(),
              expires_at=CASE WHEN NOT s.api_token AND least(
                  now()+CASE WHEN s.app IS NULL THEN interval '30 days' ELSE interval '90 days' END,
                  s.created_at+interval '365 days') > s.expires_at+interval '1 day'
                THEN least(
                  now()+CASE WHEN s.app IS NULL THEN interval '30 days' ELSE interval '90 days' END,
                  s.created_at+interval '365 days')
                ELSE s.expires_at END
            FROM active
            WHERE s.id=active.session AND s.revoked_at IS NULL
              AND (s.last_seen_at IS NULL OR s.last_seen_at < now() - interval '1 minute'
                   OR (s.api_token AND s.last_seen_at = s.created_at))
         ) SELECT * FROM active"
    ))
    .bind(digest)
    .fetch_optional(pool)
    .await?;
    // The copy of the server for the other accounts. This never happens unless
    // the limit was just set, or a request hides who asks.
    if let Some(found) = &found
        && found.rights.age.below_18() != crate::db::is_below_18(pool)
    {
        crate::http::note_below_18();
        return Err(sqlx::Error::Protocol(
            "the age limit of the account changed during the request".into(),
        ));
    }
    Ok(found.map(Bearer::here))
}

/// The enabled administrators, locked until the transaction ends. Whatever can
/// take one away locks them first, so that two changes at once cannot both
/// remove the last one.
pub(crate) async fn lock_administrators(conn: &mut PgConnection) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM accounts WHERE is_admin AND NOT disabled ORDER BY id FOR UPDATE",
    )
    .fetch_all(conn)
    .await
}

/// Whether the server keeps an administrator when `leaving` loses the role, is
/// disabled or is removed.
pub(crate) fn keeps_an_administrator(administrators: &[Uuid], leaving: Uuid) -> bool {
    !administrators.contains(&leaving) || administrators.len() > 1
}

/// Held until the transaction ends by whatever creates a library or changes
/// which libraries an account takes, so that an account set to all libraries
/// cannot miss one made at the same moment. Take it before any account row.
pub(crate) async fn lock_library_grants(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.library_grants',0))")
        .execute(conn)
        .await?;
    Ok(())
}

/// Give a new library to every account that takes all of them. Call it in the
/// transaction that creates the library.
pub(crate) async fn grant_new_library(conn: &mut PgConnection, library: Uuid) -> sqlx::Result<()> {
    lock_library_grants(conn).await?;
    sqlx::query(
        "INSERT INTO library_access(account_id,library_id)
         SELECT id,$1 FROM accounts WHERE all_libraries ON CONFLICT DO NOTHING",
    )
    .bind(library)
    .execute(conn)
    .await?;
    Ok(())
}

/// Set whether an account takes all libraries, also later ones. Setting it
/// grants the current ones; clearing it keeps the grants. The caller holds
/// [`lock_library_grants`].
pub(crate) async fn set_all_libraries(
    conn: &mut PgConnection,
    account: Uuid,
    all: bool,
) -> sqlx::Result<()> {
    sqlx::query("UPDATE accounts SET all_libraries=$2 WHERE id=$1")
        .bind(account)
        .bind(all)
        .execute(&mut *conn)
        .await?;
    if all {
        sqlx::query(
            "INSERT INTO library_access(account_id,library_id)
             SELECT $1,id FROM libraries WHERE removed_at IS NULL ON CONFLICT DO NOTHING",
        )
        .bind(account)
        .execute(conn)
        .await?;
    }
    Ok(())
}

/// How long a stream counts after its player last read from it, so that a
/// player that crashed does not hold its place for long.
const QUIET: &str = "60 seconds";
pub(crate) const QUIET_FOR: std::time::Duration = std::time::Duration::from_secs(60);

/// A ticket that reads again after it was quiet gave up its place, and takes one
/// anew. A route asks this only for such a ticket.
pub(crate) async fn resume_stream(pool: &PgPool, playback: Uuid) -> sqlx::Result<bool> {
    let quiet: Option<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
        "SELECT account_id,account_session_id,file_id,outside FROM playback_sessions
         WHERE id=$1 AND coalesce(last_read_at,created_at)<=clock_timestamp()-$2::interval",
    )
    .bind(playback)
    .bind(QUIET)
    .fetch_optional(pool)
    .await?;
    let Some((account, session, file, outside)) = quiet else {
        return Ok(true);
    };
    let Some(rights) = of(pool, account).await? else {
        return Ok(false);
    };
    let rights = rights.seen_from(outside);
    let mut tx = pool.begin().await?;
    if !stream_free(&mut tx, &rights, session, file).await? {
        return Ok(false);
    }
    sqlx::query("UPDATE playback_sessions SET last_read_at=clock_timestamp() WHERE id=$1")
        .bind(playback)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Whether the sign-in can start a stream of this file. Other sign-ins that play
/// count against the number; the same one never counts against itself. Books
/// are read, not streamed: they are never refused and never counted. Holds a lock
/// on the account until the transaction ends, so take it before any row. An app
/// of a compatible API that signs in again stays one device, known by its name.
/// The app chooses that name, so two devices called "iPhone" count as one. A
/// player outside the home networks also counts against those outside.
pub(crate) async fn stream_free(
    conn: &mut PgConnection,
    rights: &Rights,
    session: Uuid,
    file: Uuid,
) -> sqlx::Result<bool> {
    let most = rights.max_streams;
    let most_outside = rights.outside.max_streams.filter(|_| rights.from_outside);
    if most.is_none() && most_outside.is_none() {
        return Ok(true);
    }
    if is_book(conn, file).await? {
        return Ok(true);
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('heya.streams:'||$1::text,0))")
        .bind(rights.account)
        .execute(&mut *conn)
        .await?;
    let (others, outside): (i64, i64) = sqlx::query_as(concat!(
        "WITH signed_in AS (
             SELECT id,CASE WHEN app IS NULL OR device_name IS NULL THEN id::text
                 ELSE app||':'||device_name END AS device
             FROM account_sessions WHERE account_id=$1
         ) SELECT count(DISTINCT own.device),count(DISTINCT own.device) FILTER (WHERE p.outside)
         FROM playback_sessions p
         JOIN account_sessions s ON s.id=p.account_session_id
         JOIN signed_in own ON own.id=s.id
         JOIN library_files f ON f.id=p.file_id
         JOIN library_paths root ON root.id=f.library_path_id JOIN libraries l ON l.id=root.library_id
         WHERE p.account_id=$1 AND s.id<>$2 AND p.expires_at>clock_timestamp()
           AND own.device IS DISTINCT FROM (SELECT device FROM signed_in WHERE id=$2)
           -- One that reads and says nothing counts too, or silence would free it.
           AND (coalesce(p.last_read_at,p.created_at)>clock_timestamp()-$3::interval OR ",
        crate::http::runs!(),
        ")
           AND l.kind::text<>'books'"
    ))
    .bind(rights.account)
    .bind(session)
    .bind(QUIET)
    .fetch_one(conn)
    .await?;
    let free = |playing: i64, most: Option<i32>| most.is_none_or(|most| playing < i64::from(most));
    Ok(free(others, most) && free(outside, most_outside))
}

/// Whether the limits are still those the request was planned with. Locks the
/// account row until the transaction ends, so that a change cannot slip in
/// between this and a new ticket.
pub(crate) async fn unchanged(conn: &mut PgConnection, rights: &Rights) -> sqlx::Result<bool> {
    let now: Streaming = sqlx::query_as(
        "SELECT max_video_height,max_video_kbps,max_music_kbps,may_convert_video,max_streams
         FROM accounts WHERE id=$1 FOR SHARE",
    )
    .bind(rights.account)
    .fetch_one(&mut *conn)
    .await?;
    let age: Age = sqlx::query_as("SELECT max_age,show_unrated FROM accounts WHERE id=$1")
        .bind(rights.account)
        .fetch_one(&mut *conn)
        .await?;
    if age.max_age != rights.age.max_age || age.show_unrated != rights.age.show_unrated {
        return Ok(false);
    }
    let limits = Limits {
        max_video_height: now.max_video_height,
        max_video_kbps: now.max_video_kbps,
        max_music_kbps: now.max_music_kbps,
        may_convert_video: now.may_convert_video,
    };
    if now.max_streams != rights.max_streams {
        return Ok(false);
    }
    if !rights.from_outside {
        return Ok(limits == rights.limits);
    }
    let outside = outside_of(conn, rights.account).await?;
    Ok(outside == rights.outside && limits.within(&outside) == rights.limits)
}

/// The limits outside that count for an account, its own or the server's. A
/// change of the server's waits until the transaction ends.
async fn outside_of(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<Outside> {
    sqlx::query("SELECT FROM stream_limits FOR SHARE")
        .execute(&mut *conn)
        .await?;
    sqlx::query_as(concat!(
        "SELECT ",
        outside_columns!(),
        " FROM accounts a WHERE a.id=$1"
    ))
    .bind(account)
    .fetch_one(conn)
    .await
}

/// Store an account's own limits outside. A stricter one ends what the account
/// plays there.
pub(crate) async fn set_outside(
    conn: &mut PgConnection,
    account: Uuid,
    new: Outside,
) -> sqlx::Result<()> {
    sqlx::query("SELECT FROM accounts WHERE id=$1 FOR UPDATE")
        .bind(account)
        .execute(&mut *conn)
        .await?;
    let old = outside_of(conn, account).await?;
    sqlx::query(
        "UPDATE accounts SET outside_max_streams=$2,outside_max_video_height=$3,
            outside_max_video_kbps=$4,outside_max_music_kbps=$5 WHERE id=$1",
    )
    .bind(account)
    .bind(new.max_streams)
    .bind(new.max_video_height)
    .bind(new.max_video_kbps)
    .bind(new.max_music_kbps)
    .execute(&mut *conn)
    .await?;
    if outside_of(conn, account).await?.stricter_than(&old) {
        sqlx::query("DELETE FROM playback_sessions WHERE account_id=$1 AND outside")
            .bind(account)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// What holds for the players of all accounts.
#[derive(Clone, Copy, Debug, serde::Deserialize, serde::Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ServerLimits {
    /// Limits for players outside the home networks. Null is no limit. An account
    /// can have its own.
    outside: Outside,
    /// End a video that has been paused for this long, 5 to 1440. Null never does.
    #[schemars(range(min = 5, max = 1440))]
    pause_minutes: Option<i32>,
}

impl ServerLimits {
    pub(crate) fn valid(&self) -> bool {
        self.outside.valid(false)
            && self
                .pause_minutes
                .is_none_or(|minutes| (5..=1440).contains(&minutes))
    }
}

/// The limits of the server. `lock` keeps them until the transaction ends.
pub(crate) async fn server_limits(
    conn: &mut PgConnection,
    lock: bool,
) -> sqlx::Result<ServerLimits> {
    const READ: &str = "SELECT max_streams AS outside_max_streams,
        max_video_height AS outside_max_video_height,max_video_kbps AS outside_max_video_kbps,
        max_music_kbps AS outside_max_music_kbps FROM stream_limits";
    let lock = if lock { " FOR UPDATE" } else { "" };
    let outside = sqlx::query_as(sqlx::AssertSqlSafe(format!("{READ}{lock}")))
        .fetch_one(&mut *conn)
        .await?;
    let pause_minutes = sqlx::query_scalar("SELECT pause_minutes FROM stream_limits")
        .fetch_one(conn)
        .await?;
    Ok(ServerLimits {
        outside,
        pause_minutes,
    })
}

/// Store the limits of the server. A stricter one ends what plays outside, but
/// not of accounts that have an own value for all that became stricter.
pub(crate) async fn set_server_limits(
    conn: &mut PgConnection,
    new: ServerLimits,
) -> sqlx::Result<()> {
    let old = server_limits(conn, true).await?.outside;
    sqlx::query(
        "UPDATE stream_limits SET max_streams=$1,max_video_height=$2,max_video_kbps=$3,
            max_music_kbps=$4,pause_minutes=$5",
    )
    .bind(new.outside.max_streams)
    .bind(new.outside.max_video_height)
    .bind(new.outside.max_video_kbps)
    .bind(new.outside.max_music_kbps)
    .bind(new.pause_minutes)
    .execute(&mut *conn)
    .await?;
    let lower =
        |new: Option<i32>, old: Option<i32>| new.is_some_and(|new| old.is_none_or(|old| new < old));
    sqlx::query(
        "DELETE FROM playback_sessions p USING accounts a
         WHERE a.id=p.account_id AND p.outside AND NOT a.is_admin AND (
             ($1 AND a.outside_max_streams IS NULL) OR ($2 AND a.outside_max_video_height IS NULL)
             OR ($3 AND a.outside_max_video_kbps IS NULL)
             OR ($4 AND a.outside_max_music_kbps IS NULL))",
    )
    .bind(lower(new.outside.max_streams, old.max_streams))
    .bind(lower(new.outside.max_video_height, old.max_video_height))
    .bind(lower(new.outside.max_video_kbps, old.max_video_kbps))
    .bind(lower(new.outside.max_music_kbps, old.max_music_kbps))
    .execute(conn)
    .await?;
    Ok(())
}

/// The streaming limits of an account, as an administrator sets them. A field
/// that is null or left out is no limit.
#[derive(
    Clone, Copy, Debug, sqlx::FromRow, serde::Deserialize, serde::Serialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub(crate) struct Streaming {
    #[serde(default)]
    #[schemars(range(min = 144, max = 8640))]
    pub max_video_height: Option<i32>,
    #[serde(default)]
    #[schemars(range(min = 500, max = 200000))]
    pub max_video_kbps: Option<i32>,
    #[serde(default)]
    #[schemars(range(min = 128, max = 10000))]
    pub max_music_kbps: Option<i32>,
    /// False lets the account only play video that needs no conversion.
    #[serde(default = "yes")]
    pub may_convert_video: bool,
    /// Sign-ins that can play at the same time.
    #[serde(default)]
    #[schemars(range(min = 1, max = 100))]
    pub max_streams: Option<i32>,
}

fn yes() -> bool {
    true
}

impl Streaming {
    const NONE: Self = Self {
        max_video_height: None,
        max_video_kbps: None,
        max_music_kbps: None,
        may_convert_video: true,
        max_streams: None,
    };

    pub(crate) fn valid(&self) -> bool {
        let within = |value: Option<i32>, least, most| {
            value.is_none_or(|value| (least..=most).contains(&value))
        };
        within(self.max_video_height, 144, 8640)
            && within(self.max_video_kbps, 500, 200_000)
            && within(self.max_music_kbps, 128, 10_000)
            && within(self.max_streams, 1, 100)
    }

    pub(crate) fn limited(&self) -> bool {
        Self::NONE.stricter_than(self) || self.stricter_than(&Self::NONE)
    }

    /// Whether anything that was allowed before is not allowed now.
    fn stricter_than(&self, old: &Self) -> bool {
        let lower = |new: Option<i32>, old: Option<i32>| {
            new.is_some_and(|new| old.is_none_or(|old| new < old))
        };
        lower(self.max_video_height, old.max_video_height)
            || lower(self.max_video_kbps, old.max_video_kbps)
            || lower(self.max_music_kbps, old.max_music_kbps)
            || lower(self.max_streams, old.max_streams)
            || old.may_convert_video && !self.may_convert_video
    }
}

/// Store the limits of an account. A limit that got stricter ends the running
/// streams in the same transaction: the player asks again and gets a plan
/// within the limits, or a refusal. Raising a limit stops nothing.
pub(crate) async fn set_streaming(
    conn: &mut PgConnection,
    account: Uuid,
    new: Streaming,
) -> sqlx::Result<()> {
    let old: Streaming = sqlx::query_as(
        "SELECT max_video_height,max_video_kbps,max_music_kbps,may_convert_video,max_streams
         FROM accounts WHERE id=$1 FOR UPDATE",
    )
    .bind(account)
    .fetch_one(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE accounts SET max_video_height=$2,max_video_kbps=$3,max_music_kbps=$4,
            may_convert_video=$5,max_streams=$6 WHERE id=$1",
    )
    .bind(account)
    .bind(new.max_video_height)
    .bind(new.max_video_kbps)
    .bind(new.max_music_kbps)
    .bind(new.may_convert_video)
    .bind(new.max_streams)
    .execute(&mut *conn)
    .await?;
    if new.stricter_than(&old) {
        sqlx::query("DELETE FROM playback_sessions WHERE account_id=$1")
            .bind(account)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Whether the account has any limit that an administrator must not have.
pub(crate) async fn has_limits(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT max_video_height IS NOT NULL OR max_video_kbps IS NOT NULL
            OR max_music_kbps IS NOT NULL OR NOT may_convert_video OR max_streams IS NOT NULL
            OR NOT may_download OR max_age IS NOT NULL
            OR num_nonnulls(outside_max_streams,outside_max_video_height,
                            outside_max_video_kbps,outside_max_music_kbps)>0
         FROM accounts WHERE id=$1",
    )
    .bind(account)
    .fetch_one(conn)
    .await
}

/// Lift every limit, for an account that becomes an administrator.
pub(crate) async fn clear_limits(conn: &mut PgConnection, account: Uuid) -> sqlx::Result<()> {
    set_streaming(conn, account, Streaming::NONE).await?;
    set_outside(conn, account, Outside::default()).await?;
    sqlx::query(
        "UPDATE accounts SET may_download=true,max_age=NULL,show_unrated=false WHERE id=$1",
    )
    .bind(account)
    .execute(conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_original_over_a_limit_is_refused() {
        let film = serde_json::json!({"format":{"bit_rate":"8000000"},"streams":[
            {"codec_type":"video","width":1920,"height":800}]});
        let song = serde_json::json!({"format":{"bit_rate":"900000"},"streams":[
            {"codec_type":"audio"},
            {"codec_type":"video","width":3000,"height":3000,"disposition":{"attached_pic":1}}]});
        assert!(Limits::NONE.allows_original(&Value::Null));
        let limits = |height, video, music| Limits {
            max_video_height: height,
            max_video_kbps: video,
            max_music_kbps: music,
            may_convert_video: true,
        };
        assert!(limits(Some(1080), Some(8000), Some(320)).allows_original(&film));
        assert!(!limits(Some(720), None, None).allows_original(&film));
        assert!(!limits(None, Some(7999), None).allows_original(&film));
        // A cover is no picture in motion, and a film is no music.
        assert!(limits(Some(480), Some(1000), None).allows_original(&song));
        assert!(!limits(None, None, Some(320)).allows_original(&song));
        assert!(limits(None, None, Some(320)).allows_original(&film));
        assert!(!limits(Some(1080), None, None).allows_original(&Value::Null));
    }

    #[test]
    fn outside_the_stricter_limit_counts() {
        let outside = Outside {
            max_streams: Some(1),
            max_video_height: Some(720),
            max_video_kbps: Some(8000),
            max_music_kbps: None,
        };
        let limits = Limits {
            max_video_height: Some(1080),
            max_video_kbps: Some(4000),
            max_music_kbps: Some(320),
            may_convert_video: false,
        };
        let counts = limits.within(&outside);
        assert_eq!(counts.max_video_height, Some(720));
        assert_eq!(counts.max_video_kbps, Some(4000));
        assert_eq!(counts.max_music_kbps, Some(320));
        assert!(!counts.may_convert_video);
        assert!(outside.stricter_than(&Outside::default()));
        assert!(!Outside::default().stricter_than(&outside));
        // Only an account can say that it has no limit.
        let none = Outside {
            max_streams: Some(0),
            ..outside
        };
        assert!(outside.valid(false) && none.valid(true) && !none.valid(false));
    }

    #[test]
    fn only_a_stricter_limit_ends_streams() {
        let limited = Streaming {
            max_video_kbps: Some(4000),
            max_streams: Some(2),
            ..Streaming::NONE
        };
        assert!(limited.stricter_than(&Streaming::NONE) && limited.limited());
        assert!(!Streaming::NONE.stricter_than(&limited));
        assert!(!limited.stricter_than(&limited));
        let lower = Streaming {
            max_video_kbps: Some(3000),
            ..limited
        };
        assert!(lower.stricter_than(&limited) && !limited.stricter_than(&lower));
        assert!(!Streaming::NONE.limited());
    }

    #[test]
    fn the_last_administrator_cannot_leave() {
        let (one, two, other) = (Uuid::from_u128(1), Uuid::from_u128(2), Uuid::from_u128(3));
        assert!(!keeps_an_administrator(&[one], one));
        assert!(keeps_an_administrator(&[one, two], one));
        assert!(keeps_an_administrator(&[one], other));
    }
}
