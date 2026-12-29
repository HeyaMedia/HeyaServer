//! The lyrics that a person sees for a song, what else there is, and their
//! choice between them.

use super::{
    dictionary::{self, Dictionary},
    online::{self, Kept},
    romaji,
    sources::{self, Source, Timing},
    translation::{self, Outcome, Settings},
    *,
};
use crate::http::say::Say;

/// The name of the song's own lyrics among those to choose from.
const FILE: &str = "file";
const MAX_HIDDEN: usize = 50;

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LyricsOrigin")]
pub(super) struct Origin {
    /// `file` for the song's own lyrics, else a service and its ID.
    key: String,
    name: &'static str,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LyricsCredit")]
pub(super) struct Credit {
    text: String,
    /// The text for other languages, when it names a person.
    #[serde(skip_serializing_if = "Option::is_none")]
    say: Option<Say>,
    url: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LyricsOther")]
struct Other {
    key: String,
    name: &'static str,
    /// Null when it is known only after reading the file.
    timing: Option<&'static str>,
    /// What the service calls the song.
    title: Option<String>,
    duration_ms: Option<i64>,
}

/// Where the translated lines come from.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LyricsTranslation")]
struct Translation {
    language: String,
    /// `source` when they came with the lyrics, else `deepl` or `google`.
    maker: String,
    /// Name it where the translated lines are shown.
    name: &'static str,
}

/// The lyrics of a song as this account sees them.
#[derive(Serialize, JsonSchema)]
#[schemars(rename = "LyricsSheet")]
pub struct Sheet {
    source: Option<Origin>,
    /// `word`, `line`, `plain`, `instrumental` or `missing`.
    timing: &'static str,
    /// The language of the lyrics as far as their letters tell: `ja` or `ko`.
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<&'static str>,
    /// Add this to every time. The account chose it for this song.
    shift_ms: i32,
    lines: Vec<LyricLine>,
    /// Whom to thank below the last line, each with its link.
    credit: Vec<Credit>,
    /// What else can be chosen.
    others: Vec<Other>,
    /// How many the account hid for this song.
    hidden: usize,
    /// Present when lines have a translation.
    #[serde(skip_serializing_if = "Option::is_none")]
    translation: Option<Translation>,
    /// Why there is no translation although it was asked for: `same_language`,
    /// `limit` when the characters of the account or the month are used up,
    /// `not_allowed` or `unavailable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    untranslated: Option<&'static str>,
    /// The translators that this account can use here, the preferred one first.
    translators: Vec<&'static str>,
    /// The services are still being asked, the dictionary for Latin letters is
    /// on its way, or a translation is being made. More can be there soon.
    pending: bool,
}

pub(super) struct Shown {
    pub(super) origin: &'static str,
    pub(super) timing: Timing,
    pub(super) lines: Vec<LyricLine>,
    key: Option<String>,
    pub(super) credit: Vec<Credit>,
    others: Vec<Other>,
    choice: Choice,
    pending: bool,
}

#[derive(Default, sqlx::FromRow)]
struct Choice {
    chosen: Option<String>,
    hidden: Vec<String>,
    shift_ms: i32,
}

#[derive(Deserialize, JsonSchema)]
#[schemars(rename = "LyricsWish")]
pub struct Wish {
    /// Ask the services too when the song has lyrics of its own.
    #[serde(default)]
    others: bool,
    /// Give Japanese lines in Latin letters too.
    #[serde(default)]
    romanize: bool,
    /// Give each line in this language too, such as `en`. What is not there yet
    /// is asked from a translator, which gets the lines and nothing else.
    translate: Option<String>,
}

impl Wish {
    fn check(&self) -> Result<(), ApiError> {
        match self.translate.as_deref() {
            Some(language) if !translation::language_code(language) => Err(invalid()),
            _ => Ok(()),
        }
    }
}

#[derive(Default, Deserialize, JsonSchema)]
#[schemars(rename = "LyricsChange")]
#[serde(deny_unknown_fields, default)]
pub struct Change {
    /// The key of the lyrics to show.
    show: Option<String>,
    /// The key of wrong lyrics, which this account sees no more.
    hide: Option<String>,
    shift_ms: Option<i32>,
    /// Forget all choices for this song first.
    reset: bool,
}

fn name(origin: &str) -> &'static str {
    match origin {
        "sidecar" => "Lyrics file",
        "embedded" => "In the song",
        "catalog" => "Library",
        "unison" => "Unison",
        "lrclib" => "LRCLIB",
        _ => "Own lyrics",
    }
}

fn credit(kept: &Kept) -> Vec<Credit> {
    if kept.source == Source::Lrclib.name() {
        return vec![Credit {
            text: "Lyrics from LRCLIB".into(),
            say: None,
            url: "https://lrclib.net".into(),
        }];
    }
    let (Some(song), Some(person), Some(page)) =
        (&kept.song_url, &kept.credit_name, &kept.credit_url)
    else {
        return Vec::new();
    };
    vec![
        Credit {
            text: "Lyrics from Unison".into(),
            say: None,
            url: song.clone(),
        },
        Credit {
            text: format!("submitted by {person}"),
            say: Some(Say::one("submitted_by", "name", person.as_str())),
            url: page.clone(),
        },
    ]
}

/// The lines with a last one that thanks, for services that ask for it.
pub(super) fn with_thanks(mut lines: Vec<LyricLine>, credit: &[Credit]) -> Vec<LyricLine> {
    if let ([song, person], Some(last)) = (credit, lines.last()) {
        let end = last
            .end_ms
            .or(last.words.last().and_then(|word| word.end_ms));
        lines.push(LyricLine {
            // A moment to sing the last line, when nobody says how long it is.
            at_ms: last.at_ms.map(|at| end.unwrap_or(at + 4_000).max(at)),
            text: format!("{} ({}) · {}", song.text, song.url, person.text),
            ..LyricLine::default()
        });
    }
    lines
}

async fn choice(pool: &PgPool, account: Uuid, id: Uuid) -> sqlx::Result<Choice> {
    Ok(sqlx::query_as(
        "SELECT chosen,hidden,shift_ms FROM account_items WHERE shift_ms IS NOT NULL AND account_id=$1 AND entity_id=$2",
    )
    .bind(account)
    .bind(id)
    .fetch_optional(pool)
    .await?
    .unwrap_or_default())
}

fn lines_of(kept: &Kept) -> Option<Vec<LyricLine>> {
    sources::lines(kept.format.as_deref()?, kept.body.as_deref()?)
}

/// What to show: what the person chose, else the song's own lyrics, else those
/// with the best timing. Those with a time for each word come before own ones
/// that have none, if the server is set so. With `others` the services are asked in any case.
pub(super) async fn find(
    pool: &PgPool,
    account: Uuid,
    id: Uuid,
    others: bool,
) -> Result<Shown, ApiError> {
    let choice = choice(pool, account, id).await?;
    let hidden_here = |key: &str| choice.hidden.iter().any(|hidden| hidden == key);
    let mut online = online::read(pool, account, id, None).await?;
    let chosen = choice
        .chosen
        .as_deref()
        .filter(|key| *key != FILE && online.iter().any(|row| row.key() == **key));
    // A chosen text needs no look at the storage.
    let mut own = None;
    if chosen.is_none() && !hidden_here(FILE) {
        own = super::own(pool, account, id).await?;
    }
    let words_first = choice.chosen.as_deref() != Some(FILE)
        && own
            .as_ref()
            .is_some_and(|(_, lines)| Timing::of(lines) != Timing::Word)
        && online::words_first(pool).await?;
    let mut pending = false;
    if others || words_first || own.is_none() {
        let wait = if own.is_some() {
            online::SHORT_PATIENCE
        } else {
            online::PATIENCE
        };
        online = match online::read(pool, account, id, Some(wait)).await {
            Ok(rows) => rows,
            // Nobody could be asked. What the song has itself still shows.
            Err(error) if own.is_some() || !online.is_empty() => {
                pending = error.into_problem().1.code == online::PENDING;
                online
            }
            Err(error) => return Err(error),
        };
    }
    online.retain(|row| !hidden_here(&row.key()));
    let order = online::services(pool).await?;
    // Equal ones keep the order of their service.
    online.sort_by_key(|row| {
        let place = order
            .iter()
            .position(|service| service.name() == row.source);
        (row.timing(), place)
    });
    let has_own = own.is_some() || !hidden_here(FILE) && super::has_own(pool, id).await?;
    // Only a text that can be read may take the place of the own one.
    if words_first
        && online
            .first()
            .is_some_and(|row| lines_of(row).is_some_and(|l| Timing::of(&l) == Timing::Word))
    {
        own = None;
    }
    let shown = if own.is_some() {
        None
    } else {
        let wanted = choice.chosen.as_deref();
        let first = online
            .iter()
            .position(|row| Some(row.key().as_str()) == wanted);
        let mut tries: Vec<usize> = first.into_iter().chain(0..online.len()).collect();
        tries.dedup();
        tries.into_iter().find_map(|at| {
            let row = &online[at];
            if row.timing() == Timing::Instrumental {
                return Some((at, Vec::new()));
            }
            lines_of(row).map(|lines| (at, lines))
        })
    };
    let mut list: Vec<Other> = online
        .iter()
        .map(|row| Other {
            key: row.key(),
            name: name(&row.source),
            timing: Some(row.timing().name()),
            title: row.matched_title.clone(),
            duration_ms: row.matched_duration_ms,
        })
        .collect();
    let mut result = Shown {
        origin: "none",
        timing: Timing::Missing,
        lines: Vec::new(),
        key: None,
        credit: Vec::new(),
        others: Vec::new(),
        choice,
        pending,
    };
    if let Some((origin, lines)) = own {
        (result.origin, result.timing) = (origin, Timing::of(&lines));
        (result.lines, result.key) = (lines, Some(FILE.to_owned()));
    } else {
        if let Some((at, lines)) = shown {
            let row = &online[at];
            result.origin = order
                .iter()
                .find(|service| service.name() == row.source)
                .map_or("none", |service| service.name());
            result.timing = match row.timing() {
                Timing::Instrumental => Timing::Instrumental,
                _ => Timing::of(&lines),
            };
            (result.lines, result.credit) = (lines, credit(row));
            result.key = Some(list.remove(at).key);
        }
        if has_own {
            list.insert(
                0,
                Other {
                    key: FILE.to_owned(),
                    name: name(FILE),
                    timing: None,
                    title: None,
                    duration_ms: None,
                },
            );
        }
    }
    result.others = list;
    Ok(result)
}

/// Lines without what was not asked for.
pub(super) fn forget_romanized(lines: &mut [LyricLine]) {
    for line in lines {
        line.romanized = None;
    }
}

fn language(lines: &[LyricLine]) -> Option<&'static str> {
    let hangul = |c: char| matches!(c, '\u{ac00}'..='\u{d7a3}');
    if lines.iter().any(|line| romaji::is_japanese(&line.text)) {
        return Some("ja");
    }
    let korean = lines.iter().any(|line| line.text.contains(hangul));
    korean.then_some("ko")
}

fn romanized(reader: &romaji::Reader, text: &str, words: &[LyricWord]) -> Option<Romanized> {
    if words.is_empty() {
        let text = reader.parts(&[text])?.remove(0);
        return Some(Romanized {
            text,
            words: Vec::new(),
        });
    }
    let parts: Vec<&str> = words.iter().map(|word| word.text.as_str()).collect();
    let parts = reader.parts(&parts)?;
    Some(Romanized {
        text: parts.concat().trim().to_owned(),
        words: words
            .iter()
            .zip(parts)
            .map(|(word, text)| LyricWord {
                at_ms: word.at_ms,
                end_ms: word.end_ms,
                text,
            })
            .collect(),
    })
}

/// The sheet as it was asked for.
async fn dressed(
    pool: &PgPool,
    session: &Session,
    shown: Shown,
    wish: &Wish,
) -> Result<Json<Sheet>, ApiError> {
    let mut sheet = Sheet::from(shown);
    spell(&mut sheet, wish).await?;
    translate(pool, session, &mut sheet, wish.translate.as_deref()).await?;
    Ok(Json(sheet))
}

async fn translate(
    pool: &PgPool,
    session: &Session,
    sheet: &mut Sheet,
    language: Option<&str>,
) -> Result<(), ApiError> {
    let settings = Settings::read(pool).await?;
    let allowed = session.rights.permissions.may_translate;
    if allowed {
        sheet.translators = settings.ready().into_iter().map(|m| m.name()).collect();
    }
    let Some(language) = language.filter(|_| !sheet.lines.is_empty()) else {
        return Ok(());
    };
    // What came with the lyrics is by somebody who knows the song.
    let mut given = false;
    for line in &mut sheet.lines {
        let own = |(known, _): &&(String, String)| known == language;
        let near = |(known, _): &&(String, String)| translation::same_language(known, language);
        let found = line.given.iter().find(own).or(line.given.iter().find(near));
        line.translation = found.map(|(_, text)| text.clone());
        given |= line.translation.is_some();
    }
    if given {
        sheet.translation = Some(Translation {
            language: language.to_owned(),
            maker: "source".into(),
            name: sheet
                .source
                .as_ref()
                .map_or("Library", |source| source.name),
        });
        return Ok(());
    }
    if !allowed {
        sheet.untranslated = Some("not_allowed");
        return Ok(());
    }
    // The lines, and behind them the voices behind.
    let behind = sheet
        .lines
        .iter()
        .filter_map(|line| line.background.as_ref());
    let texts: Vec<String> = sheet
        .lines
        .iter()
        .map(|line| line.text.clone())
        .chain(behind.map(|behind| behind.text.clone()))
        .collect();
    let from = translation::spoken(&texts);
    if from.is_some_and(|from| translation::same_language(from, language)) {
        sheet.untranslated = Some("same_language");
        return Ok(());
    }
    let account = session.user;
    let outcome = translation::read(
        pool,
        settings,
        account,
        texts.clone(),
        from,
        language.to_owned(),
    )
    .await?;
    let made = match outcome {
        Outcome::Here(made) if made.needless(language) => {
            sheet.untranslated = Some("same_language");
            return Ok(());
        }
        Outcome::Here(made) => made,
        Outcome::Pending => {
            sheet.pending = true;
            return Ok(());
        }
        Outcome::Limit => {
            sheet.untranslated = Some("limit");
            return Ok(());
        }
        Outcome::Unavailable => {
            sheet.untranslated = Some("unavailable");
            return Ok(());
        }
    };
    sheet.translation = made.maker().map(|maker| Translation {
        language: language.to_owned(),
        maker: maker.name().into(),
        name: maker.label(),
    });
    // A line that is the same in both languages needs no second one.
    let mut made = made
        .lines
        .into_iter()
        .zip(texts)
        .map(|(line, text)| Some(line).filter(|line| !line.is_empty() && *line != text));
    for line in &mut sheet.lines {
        line.translation = made.next().flatten();
    }
    for behind in sheet
        .lines
        .iter_mut()
        .filter_map(|line| line.background.as_mut())
    {
        behind.translation = made.next().flatten();
    }
    Ok(())
}

async fn spell(sheet: &mut Sheet, wish: &Wish) -> Result<(), ApiError> {
    if !wish.romanize || sheet.language != Some("ja") {
        forget_romanized(&mut sheet.lines);
        return Ok(());
    }
    match dictionary::get() {
        Dictionary::Ready(reader) => {
            let mut lines = std::mem::take(&mut sheet.lines);
            sheet.lines = tokio::task::spawn_blocking(move || {
                for line in &mut lines {
                    // What came with the lyrics is better than a dictionary.
                    if line.romanized.is_none() {
                        line.romanized = romanized(&reader, &line.text, &line.words);
                    }
                    if let Some(behind) = &mut line.background {
                        behind.romanized = romanized(&reader, &behind.text, &behind.words);
                    }
                }
                lines
            })
            .await
            .map_err(ApiError::unavailable)?;
        }
        Dictionary::Coming => sheet.pending = true,
        Dictionary::Away => {}
    }
    Ok(())
}

impl From<Shown> for Sheet {
    fn from(shown: Shown) -> Self {
        Self {
            source: shown.key.map(|key| Origin {
                key,
                name: name(shown.origin),
            }),
            timing: shown.timing.name(),
            language: language(&shown.lines),
            shift_ms: shown.choice.shift_ms,
            lines: shown.lines,
            credit: shown.credit,
            others: shown.others,
            hidden: shown.choice.hidden.len(),
            translation: None,
            untranslated: None,
            translators: Vec::new(),
            pending: shown.pending,
        }
    }
}

pub async fn read(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(wish): Query<Wish>,
) -> Result<Json<Sheet>, ApiError> {
    wish.check()?;
    let shown = find(&pool, session.user, id, wish.others).await?;
    dressed(&pool, &session, shown, &wish).await
}

/// Store what a person wants for one song, and answer with what they see now.
pub async fn choose(
    session: Session,
    State(pool): State<PgPool>,
    Path(Identity { id }): Path<Identity>,
    Query(wish): Query<Wish>,
    Json(change): Json<Change>,
) -> Result<Json<Sheet>, ApiError> {
    let account = session.user;
    wish.check()?;
    if change.shift_ms.is_some_and(|ms| ms.unsigned_abs() > 10_000) {
        return Err(invalid());
    }
    // This also refuses a song that the account may not open.
    let online = online::read(&pool, account, id, None).await?;
    for key in [&change.show, &change.hide].into_iter().flatten() {
        let there = match key.as_str() {
            FILE => super::has_own(&pool, id).await?,
            key => online.iter().any(|row| row.key() == key),
        };
        if !there {
            return Err(hidden());
        }
    }
    let mut tx = pool.begin().await?;
    if change.reset {
        // A first play may commit while we wait for this row. Decide what to
        // keep on the locked version, even if it now has progress.
        sqlx::query(
            "MERGE INTO account_items p USING (VALUES ($1::uuid,$2::uuid)) AS item(account_id,entity_id)
             ON p.account_id=item.account_id AND p.entity_id=item.entity_id AND p.shift_ms IS NOT NULL
             WHEN MATCHED AND p.position_unit IS NOT NULL THEN UPDATE SET chosen=NULL,hidden=NULL,shift_ms=NULL
             WHEN MATCHED THEN DELETE",
        )
            .bind(account)
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    if change.show.is_some() || change.hide.is_some() || change.shift_ms.is_some() {
        // What is shown is no longer hidden, and what is hidden no longer chosen.
        sqlx::query(
            "INSERT INTO account_items AS c(account_id,entity_id,chosen,hidden,shift_ms)
             VALUES($1,$2,$3,CASE WHEN $4::text IS NULL THEN '{}' ELSE ARRAY[$4] END,coalesce($5,0))
             ON CONFLICT(account_id,entity_id) DO UPDATE SET
               chosen=coalesce($3,CASE WHEN c.chosen=$4 THEN NULL ELSE c.chosen END),
               hidden=CASE WHEN c.shift_ms IS NULL THEN excluded.hidden ELSE (CASE WHEN $4::text IS NULL THEN array_remove(c.hidden,$3)
                 ELSE array_append(array_remove(array_remove(c.hidden,$3),$4),$4) END)
                 [greatest(1,cardinality(c.hidden)-$6+2):] END,
               shift_ms=coalesce($5,c.shift_ms,0)",
        )
        .bind(account)
        .bind(id)
        .bind(&change.show)
        .bind(&change.hide)
        .bind(change.shift_ms)
        .bind(MAX_HIDDEN as i32)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let shown = find(&pool, account, id, false).await?;
    dressed(&pool, &session, shown, &wish).await
}
