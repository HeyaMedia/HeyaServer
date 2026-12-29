use chrono::{DateTime, Utc};
use sqlx::{PgConnection, QueryBuilder};
use uuid::Uuid;

#[derive(PartialEq, sqlx::FromRow)]
pub(super) struct Cursor {
    pub position: i64,
    pub position_unit: String,
    pub finished: bool,
    pub reading_file_id: Option<Uuid>,
    pub reading_spine_item: Option<String>,
    pub reading_page: Option<i32>,
    pub reading_progression: Option<f32>,
    pub audiobook_chapter_id: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
pub(super) struct Prior {
    #[sqlx(flatten)]
    pub cursor: Cursor,
    pub undo_expires_at: Option<DateTime<Utc>>,
    pub undo_token: Option<Uuid>,
    pub can_restore: bool,
    pub preserve_hidden: bool,
}

pub(super) async fn prior(
    db: &mut PgConnection,
    account: Uuid,
    id: Uuid,
    lock: bool,
) -> sqlx::Result<Option<Prior>> {
    let mut sql = QueryBuilder::new(
        "SELECT position,position_unit,finished,reading_file_id,reading_spine_item,reading_page,
            reading_progression,audiobook_chapter_id,undo_expires_at,undo_token,
            previous_position IS NOT NULL AS can_restore,
            continue_hidden AND shelf_changed_at IS DISTINCT FROM undo_expires_at-interval '10 minutes' AS preserve_hidden
         FROM account_items WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2",
    );
    if lock {
        sql.push(" FOR UPDATE");
    }
    sql.build_query_as()
        .bind(account)
        .bind(id)
        .fetch_optional(db)
        .await
}

impl Cursor {
    pub(super) async fn persist(
        self,
        tx: &mut PgConnection,
        account: Uuid,
        id: Uuid,
        observed: DateTime<Utc>,
        undo: Option<Uuid>,
    ) -> sqlx::Result<Option<Uuid>> {
        sqlx::query_scalar(
            "INSERT INTO account_items AS p(account_id,entity_id,position,position_unit,finished,
                last_played_at,reading_file_id,reading_spine_item,reading_page,reading_progression,
                audiobook_chapter_id,undo_expires_at,undo_token,updated_at,last_observed_at,shelf_changed_at)
             VALUES($1,$2,$3,$4,$5,CASE WHEN $12::uuid IS NULL THEN $6 END,$7,$8,$9,$10,$11,
                CASE WHEN $12 IS NOT NULL THEN $6::timestamptz+interval '10 minutes' END,
                $12,$6,CASE WHEN $12 IS NULL THEN $6 END,
                CASE WHEN $12 IS NOT NULL THEN $6 ELSE clock_timestamp() END)
             ON CONFLICT(account_id,entity_id) DO UPDATE SET
                position=excluded.position,position_unit=excluded.position_unit,finished=excluded.finished,
                last_played_at=coalesce(excluded.last_played_at,p.last_played_at),continue_hidden=false,
                updated_at=excluded.updated_at,last_observed_at=coalesce(excluded.last_observed_at,p.last_observed_at),
                shelf_changed_at=excluded.shelf_changed_at,undo_token=excluded.undo_token,position_unknown=false,
                reading_file_id=excluded.reading_file_id,reading_spine_item=excluded.reading_spine_item,
                reading_page=excluded.reading_page,reading_progression=excluded.reading_progression,
                audiobook_chapter_id=excluded.audiobook_chapter_id,undo_expires_at=excluded.undo_expires_at,
                previous_position=CASE WHEN $12 IS NOT NULL THEN p.position END,
                previous_position_unknown=CASE WHEN $12 IS NOT NULL THEN p.position_unknown END,
                previous_position_unit=CASE WHEN $12 IS NOT NULL THEN p.position_unit END,
                previous_finished=CASE WHEN $12 IS NOT NULL THEN p.finished END,
                previous_play_count=CASE WHEN $12 IS NOT NULL THEN p.play_count END,
                previous_last_played_at=CASE WHEN $12 IS NOT NULL THEN p.last_played_at END,
                previous_preferred_file_id=CASE WHEN $12 IS NOT NULL THEN p.preferred_file_id END,
                previous_continue_hidden=CASE WHEN $12 IS NOT NULL THEN p.continue_hidden END,
                previous_reading_file_id=CASE WHEN $12 IS NOT NULL THEN p.reading_file_id END,
                previous_reading_spine_item=CASE WHEN $12 IS NOT NULL THEN p.reading_spine_item END,
                previous_reading_page=CASE WHEN $12 IS NOT NULL THEN p.reading_page END,
                previous_reading_progression=CASE WHEN $12 IS NOT NULL THEN p.reading_progression END,
                previous_audiobook_chapter_id=CASE WHEN $12 IS NOT NULL THEN p.audiobook_chapter_id END
             WHERE p.position_unit IS NULL OR $12 IS NOT NULL OR greatest(p.updated_at,p.last_observed_at)<excluded.last_observed_at
             RETURNING undo_token",
        )
        .bind(account)
        .bind(id)
        .bind(self.position)
        .bind(self.position_unit)
        .bind(self.finished)
        .bind(observed)
        .bind(self.reading_file_id)
        .bind(self.reading_spine_item)
        .bind(self.reading_page)
        .bind(self.reading_progression)
        .bind(self.audiobook_chapter_id)
        .bind(undo)
        .fetch_optional(tx)
        .await
        .map(Option::flatten)
    }
}

pub(super) async fn touch(
    tx: &mut PgConnection,
    account: Uuid,
    id: Uuid,
    observed: DateTime<Utc>,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE account_items SET last_observed_at=$3 WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2
         AND greatest(updated_at,last_observed_at)<$3",
    )
    .bind(account)
    .bind(id)
    .bind(observed)
    .execute(tx)
    .await?;
    Ok(())
}

pub(super) async fn restore(
    tx: &mut PgConnection,
    account: Uuid,
    id: Uuid,
    prior: Prior,
    receipt: Uuid,
    now: DateTime<Utc>,
) -> sqlx::Result<bool> {
    if prior.undo_token != Some(receipt)
        || !prior.undo_expires_at.is_some_and(|expiry| expiry > now)
    {
        return Ok(false);
    }
    let sql = if prior.can_restore {
        "UPDATE account_items SET position=previous_position,position_unit=previous_position_unit,
            finished=previous_finished,play_count=previous_play_count,last_played_at=previous_last_played_at,
            preferred_file_id=previous_preferred_file_id,
            continue_hidden=CASE WHEN shelf_changed_at=undo_expires_at-interval '10 minutes'
                THEN previous_continue_hidden ELSE continue_hidden END,
            reading_file_id=previous_reading_file_id,reading_spine_item=previous_reading_spine_item,
            reading_page=previous_reading_page,reading_progression=previous_reading_progression,
            audiobook_chapter_id=previous_audiobook_chapter_id,undo_expires_at=NULL,undo_token=NULL,
            shelf_changed_at=clock_timestamp(),updated_at=clock_timestamp(),
            previous_position=NULL,previous_position_unit=NULL,previous_finished=NULL,previous_play_count=NULL,
            previous_last_played_at=NULL,previous_preferred_file_id=NULL,previous_continue_hidden=NULL,
            previous_reading_file_id=NULL,previous_reading_spine_item=NULL,previous_reading_page=NULL,
            previous_reading_progression=NULL,previous_audiobook_chapter_id=NULL,
            position_unknown=coalesce(previous_position_unknown,false),previous_position_unknown=NULL
         WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2"
    } else if prior.preserve_hidden {
        "UPDATE account_items SET position=0,finished=false,last_played_at=NULL,
            reading_file_id=NULL,reading_spine_item=NULL,reading_page=NULL,reading_progression=NULL,
            audiobook_chapter_id=NULL,undo_expires_at=NULL,undo_token=NULL,
            shelf_changed_at=clock_timestamp(),updated_at=clock_timestamp()
         WHERE position_unit IS NOT NULL AND account_id=$1 AND entity_id=$2"
    } else {
        let cleared = sqlx::query("UPDATE account_items SET position_unit=NULL
            WHERE position_unit IS NOT NULL AND shift_ms IS NOT NULL AND account_id=$1 AND entity_id=$2")
            .bind(account).bind(id).execute(&mut *tx).await?;
        if cleared.rows_affected() != 0 {
            crate::http::events::notify_watch(tx, account, id).await?;
            return Ok(true);
        }
        "DELETE FROM account_items WHERE position_unit IS NOT NULL AND shift_ms IS NULL AND account_id=$1 AND entity_id=$2"
    };
    let result = sqlx::query(sql)
        .bind(account)
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let changed = result.rows_affected() != 0;
    if changed && !prior.can_restore && !prior.preserve_hidden {
        crate::http::events::notify_watch(tx, account, id).await?;
    }
    Ok(changed)
}
