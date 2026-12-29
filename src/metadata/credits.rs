//! Publish display credits with local person identities.
use super::{Tx, writer::clean};
use heya_metadata_client::api::{Detail, Record};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use uuid::Uuid;

/// person, role, character, job, department, ordinal
type Saved = (
    Uuid,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i32,
);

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

pub async fn apply(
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
    let saved: Vec<Saved> = sqlx::query_as(
        "SELECT c.person_id,c.role,c.character,c.job,c.department,c.ordinal
        FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id WHERE c.entity_id=$1
        AND c.role=ANY($2) AND (c.role IN ('cast','crew') OR EXISTS (
            SELECT FROM unnest(p.external_keys) k WHERE k LIKE 'provider:book:%'))",
    )
    .bind(id)
    .bind(&replace)
    .fetch_all(&mut **tx)
    .await?;
    if credits
        .iter()
        .any(|c| matches!(c.role, "author" | "narrator"))
    {
        let local: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT c.role FROM item_credits c JOIN people p ON c.credit_type='person' AND p.id=c.person_id
            WHERE c.entity_id=$1 AND c.role IN ('author','narrator') AND NOT EXISTS (
                SELECT FROM unnest(p.external_keys) k WHERE k LIKE 'provider:book:%')",
        )
        .bind(id)
        .fetch_all(&mut **tx)
        .await?;
        credits.retain(|c| !local.iter().any(|role| role == c.role));
    }
    let people = people(tx, &credits).await?;
    let wanted: BTreeSet<Saved> = credits
        .iter()
        .map(|c| {
            (
                people[c.key.as_str()],
                c.role.to_owned(),
                c.character.map(str::to_owned),
                c.job.map(str::to_owned),
                None,
                c.ordinal,
            )
        })
        .collect();
    // Most refreshes bring the same credits. Then nothing is written.
    if saved.len() == wanted.len() && saved.iter().all(|credit| wanted.contains(credit)) {
        return Ok(());
    }
    if !saved.is_empty() {
        sqlx::query(
            "DELETE FROM item_credits c USING people p WHERE c.credit_type='person' AND c.entity_id=$1 AND c.person_id=p.id
            AND c.role=ANY($2) AND (c.role IN ('cast','crew') OR EXISTS (
                SELECT FROM unnest(p.external_keys) k WHERE k LIKE 'provider:book:%'))",
        )
        .bind(id)
        .bind(&replace)
        .execute(&mut **tx)
        .await?;
    }
    if wanted.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO item_credits(credit_type,entity_id,person_id,role,character,job,ordinal)
        SELECT 'person',$1,c.person,c.role,c.character,c.job,c.ordinal
        FROM unnest($2::uuid[],$3::text[],$4::text[],$5::text[],$6::int[])
            c(person,role,character,job,ordinal) ON CONFLICT DO NOTHING",
    )
    .bind(id)
    .bind(wanted.iter().map(|c| c.0).collect::<Vec<_>>())
    .bind(wanted.iter().map(|c| c.1.as_str()).collect::<Vec<_>>())
    .bind(wanted.iter().map(|c| c.2.as_deref()).collect::<Vec<_>>())
    .bind(wanted.iter().map(|c| c.3.as_deref()).collect::<Vec<_>>())
    .bind(wanted.iter().map(|c| c.5).collect::<Vec<_>>())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The person behind each key of these credits. New people are added, and a
/// known one takes the new name and picture.
async fn people<'a>(
    tx: &mut Tx<'_>,
    credits: &'a [Credit<'_>],
) -> sqlx::Result<BTreeMap<&'a str, Uuid>> {
    // The last credit of a person says how they are called.
    let mut named: BTreeMap<&str, (&str, Option<&str>)> = BTreeMap::new();
    for credit in credits {
        let person = named.entry(&credit.key).or_default();
        *person = (credit.name, credit.photo.or(person.1));
    }
    if named.is_empty() {
        return Ok(BTreeMap::new());
    }
    let keys: Vec<&str> = named.keys().copied().collect();
    let existing: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT DISTINCT ON (k.key) k.key,p.id FROM people p CROSS JOIN LATERAL unnest(p.external_keys) k(key)
         WHERE p.external_keys && $1::text[] AND k.key=ANY($1) ORDER BY k.key,p.id",
    ).bind(&keys).fetch_all(&mut **tx).await?;
    let existing: BTreeMap<String, Uuid> = existing.into_iter().collect();
    let mut people = BTreeMap::new();
    let mut known = BTreeMap::new();
    let (mut ids, mut names, mut photos, mut new) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for (key, (name, photo)) in named {
        if let Some(&id) = existing.get(key) {
            people.insert(key, id);
            known.insert(id, (name, photo));
        } else {
            let id = Uuid::now_v7();
            people.insert(key, id);
            ids.push(id);
            names.push(name);
            photos.push(photo);
            new.push(key);
        }
    }
    if !known.is_empty() {
        sqlx::query(
            "UPDATE people p SET name=n.name,photo=coalesce(n.photo,p.photo)
             FROM unnest($1::uuid[],$2::text[],$3::text[]) n(id,name,photo) WHERE p.id=n.id
             AND (p.name IS DISTINCT FROM n.name
                  OR (n.photo IS NOT NULL AND p.photo IS DISTINCT FROM n.photo))",
        )
        .bind(known.keys().copied().collect::<Vec<_>>())
        .bind(known.values().map(|p| p.0).collect::<Vec<_>>())
        .bind(known.values().map(|p| p.1).collect::<Vec<_>>())
        .execute(&mut **tx)
        .await?;
    }
    if !new.is_empty() {
        sqlx::query(
            "INSERT INTO people(id,name,photo,external_keys)
             SELECT n.id,n.name,n.photo,ARRAY[n.key]
             FROM unnest($1::uuid[],$2::text[],$3::text[],$4::text[]) n(id,name,photo,key)",
        )
        .bind(ids)
        .bind(names)
        .bind(photos)
        .bind(new)
        .execute(&mut **tx)
        .await?;
    }
    Ok(people)
}

pub(super) async fn clear(tx: &mut Tx<'_>, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM item_credits c USING people p WHERE c.credit_type='person' AND c.entity_id=$1 AND c.person_id=p.id
        AND (c.role IN ('cast','crew') OR EXISTS (SELECT FROM unnest(p.external_keys) k WHERE k LIKE 'provider:book:%'))")
        .bind(id).execute(&mut **tx).await?;
    Ok(())
}
