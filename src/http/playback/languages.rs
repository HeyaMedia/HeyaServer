//! Which tracks an account gets when it does not choose any. A film, a series
//! and a library can each have languages that differ from the account's own.
//! Switching tracks during playback saves the choice for the film or series.
use std::collections::BTreeMap;

use super::{tracks::languages, *};
use aide::axum::routing::put_with;

pub fn routes() -> ApiRouter<PgPool> {
    ApiRouter::new()
        .api_route(
            "/v1/languages/rules",
            get_with(list, |op| {
                protected(op)
                    .id("languageRules")
                    .tag("Playback")
                    .summary("List the libraries, series and films with their own languages")
                    .response::<200, Json<Vec<Rule>>>()
            }),
        )
        .api_route(
            "/v1/languages/rules/{id}",
            put_with(change, |op| {
                protected(op)
                    .id("setLanguageRule")
                    .tag("Playback")
                    .summary("Set the track choices of a library, series or film for this account")
                    .response::<204, ()>()
                    .response::<400, Json<Problem>>()
                    .response::<404, Json<Problem>>()
            }),
        )
}

const AUDIO: &str = "audio_language";
const SUBTITLES: &str = "subtitles";
const FOREIGN_ONLY: &str = "subtitles_foreign_only";
const COMMENTARY: &str = "audio_commentary";
// Kept with a choice made while watching or on the page, to tell tracks of one
// language apart. They have no settings of their own.
const CHANNELS: &str = "audio_channels";
const CODEC: &str = "audio_codec";
const KIND: &str = "subtitles_kind";
/// All that is kept of a chosen audio track, and of a chosen subtitle.
pub(super) const AUDIO_KEYS: &[&str] = &[AUDIO, COMMENTARY, CHANNELS, CODEC];
pub(super) const SUBTITLE_KEYS: &[&str] = &[SUBTITLES, FOREIGN_ONLY, KIND];

/// The config key of a library's, series' or film's own setting.
fn scoped(base: &str, id: Uuid) -> String {
    format!("{base}_{}", id.simple())
}

#[derive(Serialize, JsonSchema, sqlx::FromRow)]
#[schemars(rename = "LanguageRule")]
struct Rule {
    /// The ID of the library, series or film.
    id: Uuid,
    #[schemars(extend("enum" = ["library","series","movie"]))]
    kind: String,
    title: String,
    /// Null follows the library, then the account.
    audio: Option<String>,
    subtitles: Option<String>,
    /// Show subtitles only when the audio is in another language.
    subtitles_foreign_only: Option<bool>,
    /// Play the commentary track when the file has one.
    commentary: Option<bool>,
}

/// The libraries, series and films that the account can open.
const VISIBLE: &str = "
    SELECT l.id,'library' AS kind,l.name AS title FROM libraries l
    JOIN library_access a ON a.library_id=l.id AND a.account_id=$1 WHERE l.removed_at IS NULL
    UNION ALL
    SELECT e.id,e.kind,e.display_title FROM entities e JOIN libraries l ON l.id=e.library_id
    JOIN library_access a ON a.library_id=l.id AND a.account_id=$1
    WHERE l.removed_at IS NULL AND e.kind IN ('series','movie')
        AND coalesce(e.min_age,(SELECT age_unrated($1)))<=(SELECT age_ceiling($1))";

async fn list(session: Session, State(pool): State<PgPool>) -> Result<Json<Vec<Rule>>> {
    let rules = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH own AS (
            SELECT right(key,32)::uuid AS id,
                max(value) FILTER(WHERE left(key,-33)='audio_language') AS audio,
                max(value) FILTER(WHERE left(key,-33)='subtitles') AS subtitles,
                bool_or(value='true') FILTER(WHERE left(key,-33)='subtitles_foreign_only')
                    AS subtitles_foreign_only,
                bool_or(value='true') FILTER(WHERE left(key,-33)='audio_commentary')
                    AS commentary
            FROM config WHERE account_id=$1
                AND key ~ '^(audio_language|subtitles|subtitles_foreign_only|audio_commentary)_[0-9a-f]{{32}}$'
            GROUP BY 1
         ) SELECT v.id,v.kind,v.title,own.audio,own.subtitles,own.subtitles_foreign_only,
             own.commentary
         -- Each rule is looked up by its ID. A join listed every film and series first.
         FROM own CROSS JOIN LATERAL (SELECT * FROM ({VISIBLE}) a WHERE a.id=own.id OFFSET 0) v
         ORDER BY v.kind,lower(v.title)"
    )))
    .bind(session.user)
    .fetch_all(&pool)
    .await?;
    Ok(Json(rules))
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "LanguageRuleChange")]
struct Change {
    /// A code from `GET /v1/languages`. Null removes the rule.
    audio: Option<String>,
    subtitles: Option<String>,
    subtitles_foreign_only: Option<bool>,
    commentary: Option<bool>,
}

async fn change(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Json(input): Json<Change>,
) -> Result<StatusCode> {
    let known = languages();
    let allowed = |code: &Option<String>, list: &[tracks::Language]| {
        code.as_ref()
            .is_none_or(|code| list.iter().any(|known| known.code == *code))
    };
    if !allowed(&input.audio, &known.audio) || !allowed(&input.subtitles, &known.subtitles) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, "invalid_input"));
    }
    let mut tx = pool.begin().await?;
    let visible: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS(SELECT FROM ({VISIBLE}) v WHERE v.id=$2)"
    )))
    .bind(session.user)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    if !visible {
        return Err(hidden());
    }
    let flag = |value: Option<bool>| value.map(|value| value.to_string());
    for (base, value) in [
        (AUDIO, input.audio),
        (SUBTITLES, input.subtitles),
        (FOREIGN_ONLY, flag(input.subtitles_foreign_only)),
        (COMMENTARY, flag(input.commentary)),
    ] {
        let key = scoped(base, id);
        match value {
            Some(value) => {
                sqlx::query(
                    "INSERT INTO config(account_id,key,value) VALUES($1,$2,$3)
                     ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
                )
                .bind(session.user)
                .bind(key)
                .bind(value)
                .execute(&mut *tx)
                .await?;
            }
            None => {
                sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=$2")
                    .bind(session.user)
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    // What told the tracks apart belonged to the earlier choice.
    sqlx::query("DELETE FROM config WHERE account_id=$1 AND key=ANY($2)")
        .bind(session.user)
        .bind(
            [CHANNELS, CODEC, KIND]
                .map(|base| scoped(base, id))
                .to_vec(),
        )
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Keeps what an account picked while playing an item: for the film, or for the
/// series of an episode. `PUT /v1/languages/rules/{id}` removes it.
pub(super) async fn remember(
    pool: &PgPool,
    account: Uuid,
    item: Uuid,
    picked: Vec<(&'static str, String)>,
) -> Result<()> {
    if picked.is_empty() {
        return Ok(());
    }
    let (bases, values): (Vec<&str>, Vec<String>) = picked.into_iter().unzip();
    sqlx::query(
        "INSERT INTO config(account_id,key,value)
         SELECT $1,p.base||'_'||replace(t.id::text,'-',''),p.value
         FROM (SELECT CASE WHEN e.kind='episode' THEN s.parent_id ELSE e.id END AS id
               FROM entities e LEFT JOIN entities s ON s.id=e.parent_id
               WHERE e.id=$2 AND e.kind IN ('movie','episode','music_video')) t
         CROSS JOIN unnest($3::text[],$4::text[]) AS p(base,value)
         WHERE t.id IS NOT NULL
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(account)
    .bind(item)
    .bind(bases)
    .bind(values)
    .execute(pool)
    .await?;
    Ok(())
}

/// Whether the account has chosen an audio and a subtitle for the film, or for
/// the series of an episode.
pub(super) async fn remembered(pool: &PgPool, account: Uuid, item: Uuid) -> Result<(bool, bool)> {
    Ok(sqlx::query_as(
        "WITH t AS (SELECT CASE WHEN e.kind='episode' THEN s.parent_id ELSE e.id END AS id
            FROM entities e LEFT JOIN entities s ON s.id=e.parent_id WHERE e.id=$2)
         SELECT EXISTS(SELECT FROM config,t WHERE account_id=$1
                    AND key='audio_language_'||replace(t.id::text,'-','')),
                EXISTS(SELECT FROM config,t WHERE account_id=$1
                    AND key='subtitles_'||replace(t.id::text,'-',''))",
    )
    .bind(account)
    .bind(item)
    .fetch_one(pool)
    .await?)
}

/// Drops what was kept of these settings for the film, or for the series of an
/// episode, so that the account's own languages count again.
pub(super) async fn forget(pool: &PgPool, account: Uuid, item: Uuid, bases: &[&str]) -> Result<()> {
    sqlx::query(
        "DELETE FROM config c USING (SELECT CASE WHEN e.kind='episode' THEN s.parent_id ELSE e.id END AS id
            FROM entities e LEFT JOIN entities s ON s.id=e.parent_id WHERE e.id=$2) t
         WHERE c.account_id=$1 AND c.key=ANY(SELECT base||'_'||replace(t.id::text,'-','')
             FROM unnest($3::text[]) AS base)",
    )
    .bind(account)
    .bind(item)
    .bind(bases)
    .execute(pool)
    .await?;
    Ok(())
}

/// What the account wants for one file.
#[derive(Default)]
pub(super) struct Wanted(BTreeMap<String, String>);
impl Wanted {
    fn get(&self, key: &str) -> Option<&str> {
        preference(key, self.0.get(key)?)
    }
    pub fn audio(&self) -> Option<&str> {
        self.get(AUDIO)
    }
    pub fn subtitles(&self) -> Option<&str> {
        self.get(SUBTITLES)
    }
    /// Show subtitles only when the audio is in another language.
    pub fn foreign_only(&self) -> bool {
        self.get(FOREIGN_ONLY) == Some("true")
    }
    /// Play a commentary track when the file has one.
    pub fn commentary(&self) -> bool {
        self.get(COMMENTARY) == Some("true")
    }
    /// The channels and codec of the audio that was chosen.
    pub fn channels(&self) -> Option<u32> {
        self.get(CHANNELS)?.parse().ok()
    }
    pub fn codec(&self) -> Option<&str> {
        self.get(CODEC)
    }
    /// "full", "forced" or "sdh", as the subtitle that was chosen.
    pub fn kind(&self) -> Option<&str> {
        self.get(KIND)
    }
    /// The kind of subtitle to prefer when a language has several.
    pub fn format(&self) -> Option<&str> {
        self.get("subtitle_format")
    }
}

pub(super) async fn wanted(pool: &PgPool, account: Uuid, file: Uuid) -> Result<Wanted> {
    // The series or film comes first, then the library, then the account.
    let rows: Vec<(String, String)> = sqlx::query_as(
        "WITH RECURSIVE up(id,parent_id,kind) AS (
            SELECT e.id,e.parent_id,e.kind FROM entity_files m
            JOIN entities e ON e.id=m.entity_id WHERE m.file_id=$2
            UNION SELECT p.id,p.parent_id,p.kind FROM up JOIN entities p ON p.id=up.parent_id
         ), scope(suffix,rank) AS (
            SELECT '',2
            UNION ALL SELECT '_'||replace(library_id::text,'-',''),1 FROM library_files WHERE id=$2
            UNION ALL SELECT '_'||replace(id::text,'-',''),0 FROM up WHERE kind IN ('series','movie')
         ), wanted AS (
            SELECT DISTINCT ON (base) base,c.value
            FROM unnest(ARRAY['audio_language','subtitles','subtitles_foreign_only',
                'subtitle_format','audio_commentary','audio_channels','audio_codec',
                'subtitles_kind']) AS base CROSS JOIN scope
            JOIN config c ON c.account_id=$1 AND c.key=base||scope.suffix
            ORDER BY base,scope.rank,scope.suffix
         ) SELECT base,value FROM wanted",
    )
    .bind(account)
    .bind(file)
    .fetch_all(pool)
    .await?;
    Ok(Wanted(rows.into_iter().collect()))
}
