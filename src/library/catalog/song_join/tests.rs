use super::*;

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn joining_songs_keeps_a_lyric_change_in_progress() -> Result<()> {
    let postgres = crate::test_postgres::Postgres::start().await;
    let (_, pool) = postgres.database("join_lyrics").await;
    crate::db::migrate(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO accounts(id,username,password_hash) VALUES(md5('me')::uuid,'me','x');
         INSERT INTO libraries(id,name,kind) VALUES(md5('music')::uuid,'music','music');
         INSERT INTO entities(id,library_id,entity_key,kind,title,sort_title,display_title,parent_id)
           SELECT md5(k)::uuid,md5('music')::uuid,k,kind,k,k,k,md5(parent)::uuid FROM (VALUES
             ('artist','artist',NULL),('album','album','artist'),
             ('kept','track','album'),('gone','track','album')) AS songs(k,kind,parent);
         INSERT INTO account_items(account_id,entity_id,hidden,shift_ms)
           VALUES(md5('me')::uuid,md5('kept')::uuid,'{}',25);
         INSERT INTO account_items(account_id,entity_id,position_unit,play_count,hidden,shift_ms)
           VALUES(md5('me')::uuid,md5('gone')::uuid,'ms',4,'{hidden}',50);",
    )
    .execute(&pool)
    .await?;
    let (library, album, kept, gone): (Uuid, Uuid, Uuid, Uuid) = sqlx::query_as(
        "SELECT md5('music')::uuid,md5('album')::uuid,md5('kept')::uuid,md5('gone')::uuid",
    )
    .fetch_one(&pool)
    .await?;
    let track = |id| Song {
        id,
        ..song(1, 1, 1, 180000, "one.flac", None)
    };
    let joins = [(track(kept), vec![track(gone)])];
    let mut conn = pool.acquire().await?;
    let join_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
        .fetch_one(&mut *conn)
        .await?;
    let mut choice = pool.begin().await?;
    sqlx::query("UPDATE account_items SET shift_ms=75 WHERE entity_id=$1 AND shift_ms IS NOT NULL")
        .bind(kept)
        .execute(&mut *choice)
        .await?;
    let finish = async {
        crate::test_postgres::eventually("the join waits for the lyric choice", async || {
            sqlx::query_scalar::<_, bool>("SELECT pg_backend_pid()=ANY(pg_blocking_pids($1))")
                .bind(join_pid)
                .fetch_one(&mut *choice)
                .await
                .unwrap()
                .then_some(())
        })
        .await;
        choice.commit().await
    };
    let (joined, saved) = tokio::join!(apply(&mut conn, library, album, &joins), finish);
    saved?;
    assert!(joined?);
    let result: (i32, i32) = sqlx::query_as(
        "SELECT shift_ms,play_count FROM account_items
         WHERE entity_id=$1 AND shift_ms IS NOT NULL AND position_unit IS NOT NULL",
    )
    .bind(kept)
    .fetch_one(&pool)
    .await?;
    assert_eq!(result, (75, 4));
    let progress: serde_json::Value =
        sqlx::query_scalar("SELECT kept->'progress' FROM song_joins WHERE gone_id=$1")
            .bind(gone)
            .fetch_one(&pool)
            .await?;
    assert_eq!(progress[0]["play_count"], 4);
    for key in ["chosen", "hidden", "shift_ms"] {
        assert!(
            progress[0].get(key).is_none(),
            "progress snapshot contains {key}"
        );
    }
    Ok(())
}

fn song(n: u128, disc: i32, number: i32, ms: i64, file: &str, release: Option<u128>) -> Song {
    Song {
        id: Uuid::from_u128(n),
        key: n.to_string(),
        recording: Uuid::from_u128(1),
        disc,
        number: Some(number),
        ms: Some(ms),
        title: "Tide".into(),
        path: format!("A/B/{file}"),
        release: release.map(Uuid::from_u128),
        by_hand: false,
        uses: 0,
    }
}

fn joined(songs: &[Song], times: Option<usize>) -> Vec<usize> {
    let editions: BTreeSet<Uuid> = songs.iter().filter_map(|s| s.release).collect();
    let listed = editions
        .iter()
        .filter_map(|e| times.map(|n| (*e, n)))
        .collect();
    let mut sizes: Vec<_> = rows(songs, &editions, &listed)
        .iter()
        .map(Vec::len)
        .collect();
    sizes.sort_unstable();
    sizes
}

#[test]
fn one_place_takes_one_cut() {
    let near = [
        song(1, 1, 5, 190_000, "05 - Tide.flac", Some(7)),
        song(2, 1, 5, 193_000, "0105 - Tide.mp3", Some(7)),
    ];
    assert_eq!(joined(&near, None), [2]);
    let far = [
        near[0].clone(),
        song(2, 1, 5, 193_001, "05 - Tide.mp3", Some(7)),
    ];
    assert!(joined(&far, Some(1)).is_empty());
}

#[test]
fn another_place_takes_one_listing_the_stricter_length_and_the_words() {
    let flat = song(1, 1, 30, 200_000, "30 - Tide.flac", Some(7));
    let discs = song(2, 2, 14, 201_500, "0214 - Tide.mp3", Some(7));
    assert_eq!(joined(&[flat.clone(), discs.clone()], Some(1)), [2]);
    // Listed twice, or not known.
    assert!(joined(&[flat.clone(), discs.clone()], Some(2)).is_empty());
    assert!(joined(&[flat.clone(), discs], None).is_empty());
    let longer = song(2, 2, 14, 201_501, "0214 - Tide.mp3", Some(7));
    assert!(joined(&[flat.clone(), longer], Some(1)).is_empty());
    // Two versions at two places of one single.
    let club = song(2, 1, 3, 200_000, "0103 - Tide club mix.flac", Some(7));
    assert!(joined(&[flat, club], Some(1)).is_empty());
}

#[test]
fn two_releases_stay_two_and_a_file_without_one_needs_a_single_choice() {
    let one = song(1, 1, 1, 100_000, "01 - Tide.flac", Some(7));
    let other = song(2, 1, 1, 100_000, "01 - Tide.mp3", Some(8));
    assert!(joined(&[one.clone(), other.clone()], Some(1)).is_empty());
    let bare = song(3, 1, 1, 100_000, "01 - Tide.m4a", None);
    assert_eq!(joined(&[one.clone(), bare.clone()], None), [2]);
    assert!(joined(&[one, other, bare], Some(1)).is_empty());
}

#[test]
fn the_listed_place_stays_and_a_choice_by_hand_never_goes() {
    let listed = song(1, 1, 1, 1, "a", Some(7));
    let mut played = song(2, 1, 9, 1, "b", Some(7));
    played.uses = 4;
    let (kept, _) = survivor(vec![played.clone(), listed.clone()], &[(1, 1)]).unwrap();
    assert_eq!(kept.id, listed.id);
    // Without a list the one in use stays.
    let (kept, _) = survivor(vec![listed.clone(), played.clone()], &[]).unwrap();
    assert_eq!(kept.id, played.id);
    let mut chosen = listed.clone();
    chosen.by_hand = true;
    played.by_hand = true;
    assert!(survivor(vec![chosen, played], &[]).is_none());
}

#[test]
fn a_track_list_is_wanted_only_for_two_places_that_agree() {
    let one = song(1, 1, 30, 200_000, "30 - Tide.flac", Some(7));
    let editions = BTreeSet::from([Uuid::from_u128(7)]);
    let other = song(2, 2, 14, 200_500, "0214 - Tide.mp3", Some(7));
    assert!(wants_list(&[one.clone(), other], &editions));
    let same = song(2, 1, 30, 200_500, "30 - Tide.mp3", Some(7));
    assert!(!wants_list(&[one.clone(), same], &editions));
    let far = song(2, 2, 14, 260_000, "0214 - Tide.mp3", Some(7));
    assert!(!wants_list(&[one, far], &editions));
}
