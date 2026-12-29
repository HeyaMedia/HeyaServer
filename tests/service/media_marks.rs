use super::support::{Postgres, Service};

/// The quoted words between `start` and the next `end` in `text`.
fn quoted(text: &str, start: &str, end: char) -> Vec<String> {
    let from = text.find(start).expect("the list") + start.len();
    let list = &text[from..from + text[from..].find(end).expect("the end of the list")];
    list.split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// A query that names a tag that the partial index lacks cannot use it, and
/// reads all the details of all files instead.
#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn the_index_of_media_marks_holds_every_dolby_vision_tag() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    Service::new(url).cli(&["migrate"]).await;
    let index: String =
        sqlx::query_scalar("SELECT pg_get_indexdef('stream_media_marks'::regclass)")
            .fetch_one(&db)
            .await
            .unwrap();
    let named = quoted(heya_media::dolby_vision_tags!(), "(", ')');
    let held = quoted(&index, "(codec_tag_string = ANY (ARRAY[", ']');
    assert_eq!(held, named, "{index}");
}

#[tokio::test]
#[ignore = "requires Docker and disposable PostgreSQL"]
async fn mixed_file_changes_keep_counts_and_queues_separate() {
    let pg = Postgres::start().await;
    let (url, db) = pg.database("backend").await;
    Service::new(url).cli(&["migrate"]).await;
    sqlx::raw_sql(
        "INSERT INTO libraries(id,name,kind) VALUES (md5('l')::uuid,'l','tv');
         INSERT INTO library_paths(id,library_id,path) VALUES (md5('p')::uuid,md5('l')::uuid,'/p');
         INSERT INTO entities(id,library_id,entity_key,title,sort_title,display_title,kind,parent_id)
           SELECT md5(k)::uuid,md5('l')::uuid,k,k,k,k,k,md5(parent)::uuid FROM (VALUES
             ('movie',NULL),('artist',NULL),('album','artist'),('track','album')) AS s(k,parent);
         INSERT INTO library_files(id,library_id,library_path_id,path,class,size_bytes,modified_at,content_stamp,status,probed_at)
           SELECT md5(k)::uuid,md5('l')::uuid,md5('p')::uuid,k,c,bytes,now(),k,state,now()
           FROM (VALUES ('movie','primary',5,'ok'),('track','primary',10,'ok'),('art','artwork',20,'missing')) AS f(k,c,bytes,state);
         DO $$ BEGIN
           ASSERT (SELECT count(*)=2 FROM work WHERE queue='untitled');
           ASSERT (SELECT sum(files)=2 AND sum(bytes)=15 FROM library_deltas WHERE measure='files');
         END $$;
         UPDATE library_files SET size_bytes=size_bytes+1, duration_ms=5000, class='primary';
         DO $$ BEGIN
           ASSERT (SELECT count(*)=3 AND min(changes)=1 FROM work WHERE queue='previews');
           ASSERT (SELECT count(*)=3 FROM work WHERE queue='untitled');
           ASSERT (SELECT sum(bytes)=17 FROM library_deltas WHERE measure='files');
         END $$;
         DELETE FROM work WHERE queue IN ('streams','labels');
         INSERT INTO file_details(file_id,key,value)
           SELECT id,'probe_music_tag_label','North' FROM library_files;
         INSERT INTO entity_files(entity_id,file_id,library_id)
           SELECT id,id,library_id FROM library_files WHERE path<>'art';
         DO $$ BEGIN
           ASSERT (SELECT count(*)=1 AND bool_and(file_id=md5('art')::uuid) FROM work WHERE queue='untitled');
           ASSERT (SELECT count(*)=3 FROM work WHERE queue='previews');
           ASSERT (SELECT count(*)=1 AND bool_and(changed_id=md5('movie')::uuid) FROM work WHERE queue='streams');
           ASSERT (SELECT count(*)=1 AND bool_and(album_id=md5('album')::uuid) FROM work WHERE queue='labels');
         END $$;
         DELETE FROM work WHERE queue IN ('streams','labels');
         INSERT INTO file_streams(file_id,stream_index,kind) SELECT id,0,'audio' FROM library_files;
         UPDATE file_streams SET codec='aac';
         DELETE FROM file_streams;
         UPDATE library_files SET status='missing';
         UPDATE file_details SET value='South' WHERE key='probe_music_tag_label';
         DELETE FROM file_details WHERE key='probe_music_tag_label';
         INSERT INTO file_details(file_id,key,value) SELECT id,'probe_music_tag_publisher','North' FROM library_files;
         DO $$ BEGIN
           ASSERT (SELECT count(*)=4 AND bool_and(changed_id=md5('movie')::uuid) FROM work WHERE queue='streams');
           ASSERT (SELECT count(*)=3 AND bool_and(album_id=md5('album')::uuid) FROM work WHERE queue='labels');
         END $$;
         UPDATE entity_files SET part_number=2;
         DELETE FROM entity_files;
         DO $$ BEGIN
           ASSERT (SELECT count(*)=7 FROM work WHERE queue='streams');
           ASSERT (SELECT count(*)=4 FROM work WHERE queue='labels');
           ASSERT (SELECT count(*)=3 FROM work WHERE queue='untitled');
         END $$;
         UPDATE library_files SET status='ok' WHERE path='movie';
         DELETE FROM library_files;
         DO $$ BEGIN
           ASSERT (SELECT sum(files)=0 AND sum(bytes)=0 FROM library_deltas WHERE measure='files');
           ASSERT NOT EXISTS (SELECT FROM work WHERE queue IN ('previews','untitled'));
           ASSERT (SELECT count(*)=7 FROM work WHERE queue='streams');
         END $$;",
    )
    .execute(&db)
    .await
    .unwrap();
}
