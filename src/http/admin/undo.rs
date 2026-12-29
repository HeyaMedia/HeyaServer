//! Record the original rows for both manual choices and automatic matches.
use super::{PgConnection, Result, Uuid};

/// Keep what a choice can change, before the choice is written: the item, what
/// hangs below it, the artist of an album and the albums of an artist. Rows
/// that are matched already stay as they are, so only the item itself and
/// unmatched ones are kept.
pub async fn remember(
    conn: &mut PgConnection,
    batch: Uuid,
    account: Option<Uuid>,
    item: Uuid,
    choice: Uuid,
) -> Result<()> {
    keep(conn, batch, account, item, format!("select:{choice}")).await
}

/// The same before a matching rule writes its choice. A rule's choice is kept
/// apart from a person's: `rule:<id>`.
pub async fn remember_rule(
    conn: &mut PgConnection,
    batch: Uuid,
    item: Uuid,
    choice: Uuid,
) -> Result<()> {
    keep(conn, batch, None, item, format!("rule:{choice}")).await
}

async fn keep(
    conn: &mut PgConnection,
    batch: Uuid,
    account: Option<Uuid>,
    item: Uuid,
    choice: String,
) -> Result<()> {
    sqlx::query(
        "WITH ids(id) AS (
             SELECT $3::uuid
             UNION SELECT id FROM entities WHERE parent_id=$3
             UNION SELECT g.id FROM entities c JOIN entities g ON g.parent_id=c.id
                 WHERE c.parent_id=$3
             UNION SELECT id FROM entity_specs WHERE kind='album' AND primary_artist_id=$3
             UNION SELECT primary_artist_id FROM entity_specs
                 WHERE kind='album' AND id=$3 AND primary_artist_id IS NOT NULL
         )
         INSERT INTO metadata_undo AS u (batch_id,root_id,entity_id,account_id,choice_key,had_row,
             match_state,provider_entity_key,language,refreshed_at,attempts,next_retry_at,
             last_error,review_choice_key,dismissed_fingerprint,document_key,lookup_request_key,
             refresh_request_key,evidence_fingerprint,review_group,review_group_key,no_year,year)
         SELECT $1,$3,ids.id,$2,$4,m.entity_id IS NOT NULL,
             m.match_state,m.provider_entity_key,m.language,m.refreshed_at,m.attempts,m.next_retry_at,
             m.last_error,m.review_choice_key,m.dismissed_fingerprint,m.document_key,
             m.lookup_request_key,m.refresh_request_key,m.evidence_fingerprint,m.review_group,
             m.review_group_key,e.year IS NULL,e.year
         FROM ids JOIN entities e ON e.id=ids.id
         LEFT JOIN entity_metadata m ON m.entity_id=ids.id
         WHERE ids.id=$3 OR m.match_state IS DISTINCT FROM 'ready'
         ON CONFLICT (batch_id,root_id,entity_id) DO UPDATE SET
             accepted_at=now(),undone_at=NULL,choice_key=excluded.choice_key,
             had_row=excluded.had_row,match_state=excluded.match_state,
             provider_entity_key=excluded.provider_entity_key,language=excluded.language,
             refreshed_at=excluded.refreshed_at,attempts=excluded.attempts,
             next_retry_at=excluded.next_retry_at,last_error=excluded.last_error,
             review_choice_key=excluded.review_choice_key,
             dismissed_fingerprint=excluded.dismissed_fingerprint,
             document_key=excluded.document_key,lookup_request_key=excluded.lookup_request_key,
             refresh_request_key=excluded.refresh_request_key,
             evidence_fingerprint=excluded.evidence_fingerprint,
             review_group=excluded.review_group,review_group_key=excluded.review_group_key,
             no_year=excluded.no_year,year=excluded.year
         WHERE u.undone_at IS NOT NULL",
    )
    .bind(batch)
    .bind(account)
    .bind(item)
    .bind(choice)
    .execute(conn)
    .await?;
    Ok(())
}
