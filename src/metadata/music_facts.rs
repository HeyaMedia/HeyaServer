//! Save what MusicBrainz says beside the credits: where a song was made, the
//! labels of an album and which songs are covers. It comes with the credits.
use anyhow::Result;
use heya_metadata_client::{Uuid, api::CreditPage};
use std::collections::{BTreeMap, HashSet};

const ROLES: [&str; 5] = ["recorded", "mixed", "mastered", "produced", "engineered"];

#[derive(Default)]
struct Places {
    entity: Vec<Uuid>,
    role: Vec<String>,
    place: Vec<Uuid>,
    name: Vec<String>,
    area: Vec<bool>,
    city: Vec<Option<String>>,
}

#[derive(Default)]
struct Labels {
    label: Vec<Uuid>,
    ordinal: Vec<i32>,
    name: Vec<String>,
    catalog_number: Vec<Option<String>>,
}

fn places(
    album: Uuid,
    tracks: &BTreeMap<Uuid, Uuid>,
    release: Option<Uuid>,
    page: &CreditPage,
) -> Places {
    let of_album = release
        .and_then(|id| page.release_places.get(&id))
        .into_iter()
        .flatten()
        .map(|made| (album, made));
    let of_songs = tracks.iter().flat_map(|(track, recording)| {
        let found = page.recordings.get(recording);
        found
            .into_iter()
            .flat_map(|r| &r.places)
            .map(|made| (*track, made))
    });
    let mut all = Places::default();
    let mut seen = HashSet::new();
    for (entity, made) in of_album.chain(of_songs) {
        if made.name.trim().is_empty()
            || !ROLES.contains(&made.role.as_str())
            || !seen.insert((entity, made.role.as_str(), made.id))
        {
            continue;
        }
        all.entity.push(entity);
        all.role.push(made.role.clone());
        all.place.push(made.id);
        all.name.push(made.name.trim().into());
        all.area.push(made.area);
        all.city.push(made.city.clone());
    }
    all
}

fn labels(release: Option<Uuid>, page: &CreditPage) -> Labels {
    let mut all = Labels::default();
    let named = release
        .and_then(|id| page.labels.get(&id))
        .into_iter()
        .flatten();
    for (ordinal, label) in (0..).zip(named.filter(|label| !label.name.trim().is_empty())) {
        if !all.label.contains(&label.id) {
            all.label.push(label.id);
            all.ordinal.push(ordinal);
            all.name.push(label.name.trim().into());
            all.catalog_number.push(label.catalog_number.clone());
        }
    }
    all
}

/// Make the saved facts of one album and its songs equal to the page.
/// `present` holds the entities that are still there, and nothing else is written.
pub(super) async fn save(
    tx: &mut super::Tx<'_>,
    album: Uuid,
    present: &HashSet<Uuid>,
    tracks: &BTreeMap<Uuid, Uuid>,
    release: Option<Uuid>,
    page: &CreditPage,
) -> Result<()> {
    let tracks: BTreeMap<Uuid, Uuid> = tracks
        .iter()
        .filter(|(id, _)| present.contains(id))
        .map(|(id, recording)| (*id, *recording))
        .collect();
    let release = release.filter(|_| present.contains(&album));
    let entities: Vec<Uuid> = present.iter().copied().collect();
    let made = places(album, &tracks, release, page);
    sqlx::query(
        "WITH wanted AS (
             SELECT * FROM unnest($2::uuid[],$3::text[],$4::uuid[],$5::text[],$6::bool[],$7::text[])
                 w(entity_id,role,place,name,area,city)
         ), gone AS (
             DELETE FROM music_places p WHERE p.entity_id=ANY($1) AND NOT EXISTS (
                 SELECT FROM wanted w
                 WHERE w.entity_id=p.entity_id AND w.role=p.role AND w.place=p.place)
         )
         INSERT INTO music_places AS p (entity_id,role,place,name,area,city) SELECT * FROM wanted
         ON CONFLICT (entity_id,role,place) DO UPDATE
             SET name=excluded.name,area=excluded.area,city=excluded.city
             WHERE (p.name,p.area,p.city) IS DISTINCT FROM (excluded.name,excluded.area,excluded.city)",
    )
    .bind(&entities)
    .bind(made.entity)
    .bind(made.role)
    .bind(made.place)
    .bind(made.name)
    .bind(made.area)
    .bind(made.city)
    .execute(&mut **tx)
    .await?;

    let named = labels(release, page);
    sqlx::query(
        "WITH wanted AS (
             SELECT * FROM unnest($2::uuid[],$3::int[],$4::text[],$5::text[])
                 w(label,ordinal,name,catalog_number)
         ), gone AS (
             DELETE FROM music_labels l
             WHERE l.album_id=$1 AND l.label NOT IN (SELECT label FROM wanted)
         )
         INSERT INTO music_labels AS l (album_id,label,ordinal,name,catalog_number)
             SELECT $1,label,ordinal,name,catalog_number FROM wanted
         ON CONFLICT (album_id,label) DO UPDATE
             SET ordinal=excluded.ordinal,name=excluded.name,catalog_number=excluded.catalog_number
             WHERE (l.ordinal,l.name,l.catalog_number)
                 IS DISTINCT FROM (excluded.ordinal,excluded.name,excluded.catalog_number)",
    )
    .bind(album)
    .bind(named.label)
    .bind(named.ordinal)
    .bind(named.name)
    .bind(named.catalog_number)
    .execute(&mut **tx)
    .await?;

    let covers: HashSet<(Uuid, Uuid)> = tracks
        .iter()
        .filter_map(|(track, recording)| Some((*track, page.recordings.get(recording)?)))
        .flat_map(|(track, recording)| {
            let marked = |marks: &[String]| marks.iter().any(|mark| mark == "cover");
            recording
                .works
                .iter()
                .filter(move |work| marked(&work.marks))
                .map(move |work| (track, work.id))
        })
        .collect();
    let (of, work): (Vec<Uuid>, Vec<Uuid>) = covers.into_iter().unzip();
    sqlx::query(
        "WITH wanted AS (SELECT * FROM unnest($2::uuid[],$3::uuid[]) w(track_id,work)),
         gone AS (
             DELETE FROM music_covers c WHERE c.track_id=ANY($1) AND NOT EXISTS (
                 SELECT FROM wanted w WHERE w.track_id=c.track_id AND w.work=c.work)
         )
         INSERT INTO music_covers(track_id,work) SELECT * FROM wanted ON CONFLICT DO NOTHING",
    )
    .bind(&entities)
    .bind(of)
    .bind(work)
    .execute(&mut **tx)
    .await?;
    Ok(())
}
