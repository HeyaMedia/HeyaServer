//! Provider collections are ordered lists of locally matched items.
use super::{Tx, writer::clean};
use serde_json::Value;
use sqlx::Result;
use uuid::Uuid;

pub async fn apply(tx: &mut Tx<'_>, item: Uuid, display: &Value, language: &str) -> Result<()> {
    let desired = display.get("collection").and_then(|row| {
        let key = clean(row.get("id")?.as_str()?)?;
        let label = clean(row.get("label")?.as_str()?)?;
        Some((key, label))
    });
    // A library without automatic collections keeps the ones it has.
    if desired.is_some() {
        let off: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM entities e JOIN libraries_config c ON c.library_id=e.library_id
             AND c.library_path_id IS NULL AND c.key='auto_collections' AND c.value='false'
             WHERE e.id=$1)",
        )
        .bind(item)
        .fetch_one(&mut **tx)
        .await?;
        if off {
            return Ok(());
        }
    }
    let current = if let Some((key, label)) = desired {
        Some(sqlx::query_scalar::<_, Uuid>(
            "INSERT INTO lists(origin,shuffle,repeat_mode,queue_music_approximate,updated_at,tags,unlearned,id,type,name,collection_key) VALUES('saved',false,'off',false,now(),ARRAY[]::text[],false,$1,'collection',$2,$3)
             ON CONFLICT (collection_key) WHERE origin='saved' AND type='collection'
             DO UPDATE SET name=CASE WHEN $4 THEN excluded.name ELSE coalesce(lists.name,excluded.name) END
             RETURNING id",
        ).bind(Uuid::now_v7()).bind(label).bind(key).bind(matches!(language,"en-US" | "und"))
            .fetch_one(&mut **tx).await?)
    } else {
        None
    };
    sqlx::query(
        "DELETE FROM list_items i USING lists l WHERE i.origin='saved' AND l.origin='saved' AND i.list_id=l.id AND i.entity_id=$1
        AND l.type='collection' AND l.collection_key IS NOT NULL AND l.id IS DISTINCT FROM $2
        AND NOT EXISTS(SELECT FROM collection_orders o WHERE o.category='viewing' AND o.list_id=l.id)",
    )
    .bind(item)
    .bind(current)
    .execute(&mut **tx)
    .await?;
    if let Some(list) = current {
        sqlx::query(
            "INSERT INTO list_items(origin,queue_removed,queue_shuffle_added,queue_dj_added,id,list_id,entity_id,position)
            SELECT 'saved',false,false,false,$1,$2,$3,coalesce((SELECT max(position)+1 FROM list_items WHERE origin='saved' AND list_id=$2),0)
            WHERE NOT EXISTS (SELECT FROM list_items WHERE origin='saved' AND list_id=$2 AND entity_id=$3)",
        )
        .bind(Uuid::now_v7())
        .bind(list)
        .bind(item)
        .execute(&mut **tx)
        .await?;
        sqlx::query("WITH positions AS (
            SELECT item.id,(row_number() OVER (ORDER BY e.release_date NULLS LAST,e.year NULLS LAST,e.sort_title,e.id)-1)::integer AS ordinal
            FROM list_items item JOIN entities e ON item.origin='saved' AND e.id=item.entity_id WHERE item.list_id=$1)
            UPDATE list_items item SET position=p.ordinal FROM positions p
            WHERE item.origin='saved' AND item.id=p.id AND item.position<>p.ordinal")
            .bind(list).execute(&mut **tx).await?;
    }
    Ok(())
}
