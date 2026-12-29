//! Take over a new rule for genres, once for each item that has some from the
//! metadata service. A record is read again only when it changes, and a new rule
//! changes none.
//!
//! The server setting `genre_fill` holds the rule and the last item done, then
//! `done`. Only the names are asked for, 500 items at a time, and the service
//! asks no provider for them.
use super::writer::{NFO_ORDINAL, PROVIDER_ORDINAL, is_genre};
use anyhow::Result;
use heya_metadata_client::Client;
use sqlx::PgPool;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};
use uuid::Uuid;

/// Where each round is, and the kind of items that it reads. The second one is
/// for joined genres, such as 'Action & Adventure': metadata 0.1.28.
const ROUNDS: [(&str, Option<&str>); 2] =
    [("genre_fill", None), ("genre_fill_series", Some("series"))];
/// Genres that a list knows, without those of few votes: metadata 0.1.23.
const RULE: &str = "1";
const BATCH: i64 = 500;

pub(super) async fn run(pool: &PgPool, client: &Client) {
    let (mut failed, mut round) = (0, 0);
    loop {
        let Some((marker, kind)) = ROUNDS.get(round) else {
            return std::future::pending().await;
        };
        let wait = match step(pool, client, marker, *kind).await {
            Ok(more) => {
                failed = 0;
                round += usize::from(!more);
                1
            }
            Err(error) => {
                tracing::warn!(target: "heya::metadata::genres", %error, "could not read genres again");
                failed += 1;
                // The service may just be restarting, or be older than this
                // question.
                if failed < 5 { 60 } else { 900 }
            }
        };
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
}

/// Names once each, whatever their case, as a full record stores them.
fn names(genres: Vec<String>) -> Vec<String> {
    let mut known = HashSet::new();
    genres
        .into_iter()
        .filter(|name| is_genre(name) && known.insert(name.to_lowercase()))
        .take(100)
        .collect()
}

async fn step(pool: &PgPool, client: &Client, marker: &str, kind: Option<&str>) -> Result<bool> {
    let saved: Option<String> =
        sqlx::query_scalar("SELECT value FROM config WHERE account_id IS NULL AND key=$1")
            .bind(marker)
            .fetch_optional(pool)
            .await?;
    let place = saved
        .as_deref()
        .and_then(|value| value.split_once(':'))
        .filter(|(rule, _)| *rule == RULE)
        .map(|(_, place)| place);
    if place == Some("done") {
        return Ok(false);
    }
    let after = place
        .and_then(|place| Uuid::parse_str(place).ok())
        .unwrap_or_default();
    // Genres that a person chose stay as they are.
    let items: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "SELECT m.entity_id,m.provider_entity_key FROM entity_metadata m
         WHERE m.entity_id>$1 AND m.match_state='ready' AND m.provider_entity_key IS NOT NULL
           AND EXISTS (SELECT FROM entity_fields d WHERE d.field_type='detail' AND d.entity_id=m.entity_id
               AND d.key='genre' AND d.ordinal>=$2)
           AND NOT EXISTS (SELECT FROM entity_fields o
               WHERE o.field_type='edit' AND o.entity_id=m.entity_id AND o.key='genre')
           AND ($4::text IS NULL OR EXISTS (SELECT FROM entities e
               WHERE e.id=m.entity_id AND e.kind=$4))
         ORDER BY m.entity_id LIMIT $3",
    )
    .bind(after)
    .bind(PROVIDER_ORDINAL)
    .bind(BATCH)
    .bind(kind)
    .fetch_all(pool)
    .await?;
    let next = match items.last() {
        Some((last, _)) => {
            let mut keys: Vec<Uuid> = items.iter().map(|item| item.1).collect();
            keys.sort_unstable();
            keys.dedup();
            let found = client.genres(keys).await?;
            store(
                pool,
                &items,
                found
                    .into_iter()
                    .map(|item| (item.id, names(item.genres)))
                    .collect(),
            )
            .await?;
            last.to_string()
        }
        None => "done".into(),
    };
    sqlx::query(
        "INSERT INTO config(account_id,key,value) VALUES(NULL,$1,$2)
         ON CONFLICT(account_id,key) DO UPDATE SET value=excluded.value,updated_at=now()",
    )
    .bind(marker)
    .bind(format!("{RULE}:{next}"))
    .execute(pool)
    .await?;
    Ok(!items.is_empty())
}

async fn store(
    pool: &PgPool,
    items: &[(Uuid, Uuid)],
    genres: HashMap<Uuid, Vec<String>>,
) -> Result<()> {
    // An item that the service does not know keeps what it has.
    let known: Vec<_> = items
        .iter()
        .filter(|(_, key)| genres.contains_key(key))
        .collect();
    let mut tx = pool.begin().await?;
    // Another match or a hand edit may have come meanwhile.
    let current: HashSet<Uuid> = sqlx::query_scalar(
        "SELECT m.entity_id FROM entity_metadata m
         JOIN unnest($1::uuid[],$2::uuid[]) w(id,provider) ON w.id=m.entity_id
           AND w.provider=m.provider_entity_key
         WHERE m.match_state='ready' AND NOT EXISTS (SELECT FROM entity_fields o
             WHERE o.field_type='edit' AND o.entity_id=m.entity_id AND o.key='genre')
         ORDER BY m.entity_id FOR UPDATE OF m",
    )
    .bind(known.iter().map(|item| item.0).collect::<Vec<_>>())
    .bind(known.iter().map(|item| item.1).collect::<Vec<_>>())
    .fetch_all(&mut *tx)
    .await?
    .into_iter()
    .collect();
    let (mut ids, mut ordinals, mut values) = (Vec::new(), Vec::new(), Vec::new());
    for (id, key) in known.iter().filter(|(id, _)| current.contains(id)) {
        for (ordinal, name) in (PROVIDER_ORDINAL..).zip(&genres[key]) {
            ids.push(*id);
            ordinals.push(ordinal);
            values.push(name.as_str());
        }
    }
    // As a full record does: what the files say is not said twice. The stored
    // spelling can differ from the one of the service in its case.
    const WANT: &str = "SELECT w.id,w.ordinal,w.value
        FROM unnest($2::uuid[],$3::int[],$4::text[]) w(id,ordinal,value)
        WHERE NOT EXISTS (SELECT FROM entity_fields l WHERE l.field_type='detail' AND l.entity_id=w.id
            AND l.key='genre' AND l.ordinal<$5 AND lower(l.value)=lower(w.value))";
    let mut changed: Vec<Uuid> = Vec::new();
    for sql in [
        format!(
            "DELETE FROM entity_fields s WHERE s.field_type='detail' AND s.entity_id=ANY($1) AND s.key='genre'
             AND s.ordinal>=$6 AND NOT EXISTS (SELECT FROM ({WANT}) w WHERE w.id=s.entity_id
                 AND w.ordinal=s.ordinal AND lower(w.value)=lower(s.value))
             RETURNING s.entity_id"
        ),
        format!(
            "INSERT INTO entity_fields(field_type,entity_id,key,ordinal,value)
             SELECT 'detail',w.id,'genre',w.ordinal,w.value FROM ({WANT}) w
             WHERE w.id=ANY($1) AND w.ordinal>=$6 AND NOT EXISTS (SELECT FROM entity_fields s
                 WHERE s.field_type='detail' AND s.entity_id=w.id AND s.key='genre' AND s.ordinal=w.ordinal)
             RETURNING entity_id"
        ),
    ] {
        changed.extend(
            sqlx::query_scalar::<_, Uuid>(sqlx::AssertSqlSafe(sql))
                .bind(current.iter().copied().collect::<Vec<_>>())
                .bind(&ids)
                .bind(&ordinals)
                .bind(&values)
                .bind(NFO_ORDINAL)
                .bind(PROVIDER_ORDINAL)
                .fetch_all(&mut *tx)
                .await?,
        );
    }
    changed.sort_unstable();
    changed.dedup();
    sqlx::query("UPDATE entities SET changed_at=now() WHERE id=ANY($1)")
        .bind(changed)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_genre_counts_once_whatever_its_case() {
        let found = ["Rock", "rock", "Special Purpose", "Jazz"].map(String::from);
        assert_eq!(super::names(found.into()), ["Rock", "Jazz"]);
    }
}
