use std::{fs, io::Write, path::PathBuf};

use flate2::{Compression, write::GzEncoder};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::support::{Postgres, Service};

/// Each file, by the letter in it: its number, whether it is watched, and the
/// record that it shows or waits for.
async fn shown(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT substring(f.path FROM 'part-([a-z])')||' at '||t.episode_number
           ||coalesce((SELECT ' watched' FROM account_items p WHERE p.position_unit IS NOT NULL AND p.entity_id=t.id AND p.finished),'')
           ||' record '||coalesce(right(coalesce(m.review_choice_key,m.provider_entity_key::text),1),'none')
         FROM library_files f JOIN entity_files x ON x.file_id=f.id
         JOIN entity_specs t ON t.kind='episode' AND t.id=x.entity_id LEFT JOIN entity_metadata m ON m.entity_id=t.id
         WHERE f.class='primary' AND f.status<>'missing' ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

/// Each file with its series, its number and whether it is watched.
async fn places(db: &PgPool) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT substring(f.path FROM 'part-([a-z])')||' in '||s.title||' at '||t.episode_number
           ||coalesce((SELECT ' watched' FROM account_items p WHERE p.position_unit IS NOT NULL AND p.entity_id=t.id AND p.finished),'')
         FROM library_files f JOIN entity_files x ON x.file_id=f.id
         JOIN entity_specs t ON t.kind='episode' AND t.id=x.entity_id JOIN entities e ON e.id=t.id
         JOIN entities n ON n.id=e.parent_id JOIN entities s ON s.id=n.parent_id
         WHERE f.class='primary' AND f.status<>'missing' ORDER BY 1",
    )
    .fetch_all(db)
    .await
    .unwrap()
}

fn record(n: u32) -> Uuid {
    format!("00000000-0000-7000-8000-00000000000{n}")
        .parse()
        .unwrap()
}

/// A program or a person gives files other episode numbers. What was watched
/// stays with the file, and so does its title where the catalog has it there.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn a_file_with_a_new_number_keeps_its_marks_and_its_title() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    let mut service = Service::new(url);
    let data = tempfile::tempdir().unwrap();
    service.setting("HEYA_DATA_DIR", data.path().to_str().unwrap());
    service.cli(&["migrate"]).await;
    let scratch = tempfile::tempdir().unwrap();
    let folder = scratch.path().join("Night Harbour (2020)/Season 01");
    fs::create_dir_all(&folder).unwrap();
    let at = |n: u32, part: char| -> PathBuf {
        folder.join(format!("Night Harbour (2020) - S01E{n:02} part-{part}.mkv"))
    };
    let go = |part: char, from: u32, to: u32| fs::rename(at(from, part), at(to, part)).unwrap();
    // The numbers of another list, one too high from the second on.
    for (n, part) in [(1, 'a'), (3, 'b'), (4, 'c'), (5, 'd')] {
        fs::write(at(n, part), format!("video {part}")).unwrap();
    }
    let root = scratch.path().to_str().unwrap();
    service.json(&["library", "add", "shows", "tv", root]).await;
    let scan = async || {
        service
            .json(&["library", "scan", "shows", "--probe-limit", "0"])
            .await
    };
    scan().await;
    service.create_account("anna", false).await;
    let document = format!("{:032x}", 1);
    let kept = data.path().join("metadata").join(&document[30..]);
    fs::create_dir_all(&kept).unwrap();
    let file = fs::File::create(kept.join(format!("{document}.json.gz"))).unwrap();
    let mut archive = GzEncoder::new(file, Compression::fast());
    let episodes: Vec<_> = (1..5)
        .map(|n| json!({"number": n, "id": record(n), "date": null, "title": null}))
        .collect();
    let lists = json!({"season_lists": [{"number": 1, "episodes": episodes}]});
    archive.write_all(lists.to_string().as_bytes()).unwrap();
    archive.finish().unwrap();
    sqlx::query(
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key,document_key)
             SELECT id,'ready',gen_random_uuid(),$1 FROM entity_specs
             WHERE kind='series' ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key,document_key=$1",
    )
    .bind(&document)
    .execute(&db)
    .await
    .unwrap();
    // Each file shows the right title, and b and d are watched.
    sqlx::raw_sql(
        "INSERT INTO entity_metadata(entity_id,match_state,provider_entity_key)
             SELECT id,'ready',('00000000-0000-7000-8000-00000000000'||greatest(episode_number-1,1))::uuid
             FROM entity_specs WHERE kind='episode' ON CONFLICT(entity_id) DO UPDATE SET match_state='ready',
               provider_entity_key=excluded.provider_entity_key;
         INSERT INTO account_items(continue_hidden,updated_at,shelf_changed_at,position_unknown,of_song,account_id,entity_id,position,position_unit,finished,play_count)
             SELECT false,now(),now(),false,false,a.id,t.id,0,'ms',true,1 FROM accounts a JOIN entity_specs t ON t.kind='episode'
             WHERE t.episode_number IN (3,5)",
    )
    .execute(&db)
    .await
    .unwrap();
    assert_eq!(
        shown(&db).await,
        [
            "a at 1 record 1",
            "b at 3 watched record 2",
            "c at 4 record 3",
            "d at 5 watched record 4"
        ]
    );

    // The first one of the chain, a scan, and then the rest.
    go('b', 3, 2);
    scan().await;
    assert_eq!(shown(&db).await[1], "b at 2 watched record 2");
    go('c', 4, 3);
    go('d', 5, 4);
    scan().await;
    let right = [
        "a at 1 record 1",
        "b at 2 watched record 2",
        "c at 3 record 3",
        "d at 4 watched record 4",
    ];
    assert_eq!(shown(&db).await, right);
    let marks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_items WHERE position_unit IS NOT NULL AND finished",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(marks, 2, "no mark stays behind and none is made");

    // Two files change places. The titles are those of the numbers now.
    go('c', 3, 4);
    go('d', 4, 3);
    scan().await;
    let marks: Vec<String> = shown(&db)
        .await
        .iter()
        .map(|row| row.split(" record").next().unwrap().to_owned())
        .collect();
    assert_eq!(
        marks,
        ["a at 1", "b at 2 watched", "c at 4", "d at 3 watched"]
    );

    // The folder in which HeyArr keeps a file for a moment is no episode.
    let aside = scratch.path().join(".heya-trash/7/aside");
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("0"), "video x").unwrap();
    scan().await;
    assert_eq!(shown(&db).await.len(), 4);

    // A file of another show goes to that show, beside its copy there.
    let other = scratch.path().join("Day Harbour (2021)/Season 01");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("Day Harbour (2021) - S01E07 part-e.mkv"),
        "video e",
    )
    .unwrap();
    scan().await;
    fs::rename(
        at(2, 'b'),
        other.join("Day Harbour (2021) - S01E07 part-b.mkv"),
    )
    .unwrap();
    scan().await;
    assert_eq!(
        places(&db).await,
        [
            "a in Night Harbour at 1",
            "b in Day Harbour at 7 watched",
            "c in Night Harbour at 4",
            "d in Night Harbour at 3 watched",
            "e in Day Harbour at 7 watched"
        ]
    );

    // The same number in a show that nobody had before. Its folder and all.
    let new = scratch.path().join("Dusk Harbour (2022)/Season 01");
    fs::create_dir_all(&new).unwrap();
    fs::rename(
        at(3, 'd'),
        new.join("Dusk Harbour (2022) - S01E03 part-d.mkv"),
    )
    .unwrap();
    scan().await;
    let rows = places(&db).await;
    assert_eq!(rows[3], "d in Dusk Harbour at 3 watched");
    let marks: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM account_items WHERE position_unit IS NOT NULL AND finished",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(marks, 2, "nothing stays behind in the old show");

    // Two files of one episode get another number in one go.
    for part in ['b', 'e'] {
        fs::rename(
            other.join(format!("Day Harbour (2021) - S01E07 part-{part}.mkv")),
            other.join(format!("Day Harbour (2021) - S01E08 part-{part}.mkv")),
        )
        .unwrap();
    }
    scan().await;
    let rows = places(&db).await;
    assert_eq!(rows[1], "b in Day Harbour at 8 watched");
    assert_eq!(rows[4], "e in Day Harbour at 8 watched");
}
