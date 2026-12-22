//! Publish display credits with local person identities.
use super::{Tx, writer::clean};
use heya_metadata_client::api::{Detail, Record};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use uuid::Uuid;

struct Credit<'a> {
    key: String,
    name: &'a str,
    role: &'static str,
    photo: Option<&'a str>,
    character: Option<&'a str>,
    job: Option<&'a str>,
    ordinal: i32,
}

fn text(value: &Value) -> Option<&str> {
    clean(value.as_str()?).filter(|value| value.len() <= 512)
}

pub(super) async fn apply(
    tx: &mut Tx<'_>,
    id: Uuid,
    record: &Record,
    display: &Value,
) -> sqlx::Result<()> {
    let mut credits = Vec::new();
    let mut replace = Vec::new();
    if matches!(
        record.detail,
        Detail::Movie(_)
            | Detail::Tv(_)
            | Detail::Anime(_)
            | Detail::Episode(_)
            | Detail::AnimeEpisode(_)
    ) {
        replace.extend(["cast", "crew"]);
        for role in ["cast", "crew"] {
            for (ordinal, row) in display[role].as_array().into_iter().flatten().enumerate() {
                let (Some(key), Some(name)) = (text(&row["person"]), text(&row["name"])) else {
                    continue;
                };
                credits.push(Credit {
                    key: format!("provider:person:{key}"),
                    name,
                    role,
                    photo: text(&row["photo"]),
                    character: text(&row["character"]),
                    job: text(&row["job"]),
                    ordinal: ordinal as i32,
                });
            }
        }
    }
    if let Detail::Book(book) | Detail::Audiobook(book) = &record.detail {
        for (role, names) in [("author", &book.authors), ("narrator", &book.narrators)] {
            let mut seen = HashSet::new();
            for name in names
                .iter()
                .filter_map(|name| clean(name))
                .filter(|n| n.len() <= 256)
                .take(16)
            {
                let key = format!("provider:book:{}:{role}:{}", record.id, name.to_lowercase());
                if seen.insert(key.clone()) {
                    credits.push(Credit {
                        key,
                        name,
                        role,
                        photo: None,
                        character: None,
                        job: None,
                        ordinal: seen.len() as i32 - 1,
                    });
                }
            }
            if !seen.is_empty() {
                replace.push(role);
            }
        }
    }
    // Preserve local book credits. Provider-only credits are replaced on refresh.
    sqlx::query(
        "DELETE FROM credits c USING people p WHERE c.entity_id=$1 AND c.person_id=p.id
        AND c.role=ANY($2) AND (c.role IN ('cast','crew') OR EXISTS (
            SELECT FROM unnest(p.external_keys) k WHERE k LIKE 'provider:book:%'))",
    )
    .bind(id)
    .bind(&replace)
    .execute(&mut **tx)
    .await?;
    if credits.is_empty() {
        return Ok(());
    }
    let local_roles: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT role FROM credits WHERE entity_id=$1 AND role IN ('author','narrator')",
    )
    .bind(id)
    .fetch_all(&mut **tx)
    .await?;
    credits.retain(|c| !local_roles.iter().any(|role| role == c.role));
    if credits.is_empty() {
        return Ok(());
    }
    let keys: Vec<_> = credits.iter().map(|c| c.key.as_str()).collect();
    let existing: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT ON (k.key) k.key,p.id FROM people p CROSS JOIN LATERAL unnest(p.external_keys) k(key)
         WHERE p.external_keys && $1::text[] AND k.key=ANY($1) ORDER BY k.key,p.id",
    ).bind(&keys).fetch_all(&mut **tx).await?;
    let mut people: BTreeMap<_, _> = existing.into_iter().collect();
    for credit in credits {
        let person = if let Some(person) = people.get(&credit.key).copied() {
            sqlx::query("UPDATE people SET name=$2,photo=coalesce($3,photo) WHERE id=$1
                         AND (name IS DISTINCT FROM $2 OR ($3::text IS NOT NULL AND photo IS DISTINCT FROM $3))")
                .bind(person).bind(credit.name).bind(credit.photo).execute(&mut **tx).await?;
            person
        } else {
            let person = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO people(id,name,photo,external_keys) VALUES($1,$2,$3,ARRAY[$4::text])",
            )
            .bind(person)
            .bind(credit.name)
            .bind(credit.photo)
            .bind(&credit.key)
            .execute(&mut **tx)
            .await?;
            people.insert(credit.key, person);
            person
        };
        sqlx::query(
            "INSERT INTO credits(entity_id,person_id,role,character,job,ordinal)
            VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(person)
        .bind(credit.role)
        .bind(credit.character)
        .bind(credit.job)
        .bind(credit.ordinal)
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

pub(super) async fn clear(tx: &mut Tx<'_>, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM credits c USING people p WHERE c.entity_id=$1 AND c.person_id=p.id
        AND (c.role IN ('cast','crew') OR EXISTS (SELECT FROM unnest(p.external_keys) k WHERE k LIKE 'provider:book:%'))")
        .bind(id).execute(&mut **tx).await?;
    Ok(())
}
