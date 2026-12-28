//! The ID and role of a music fact that can open a list of library titles.
use super::{ApiError, invalid, music_people};
use sqlx::PgConnection;
use uuid::Uuid;

#[derive(Default)]
pub(in crate::http) struct Filter {
    pub(super) kind: Option<&'static str>,
    pub(super) id: Option<Uuid>,
    pub(super) role: Option<String>,
}

impl Filter {
    pub(in crate::http) fn parse(text: &str) -> Result<Self, ApiError> {
        let (kind, key) = text.split_once(':').ok_or_else(invalid)?;
        let parse = |id: &str| Uuid::try_parse(id).map_err(|_| invalid());
        let (kind, id, role) = match kind {
            "label" => ("label", Some(parse(key)?), None),
            "place" => ("place", Some(parse(key)?), None),
            "person" => {
                let (id, role) = key.split_once(':').ok_or_else(invalid)?;
                music_people::role(role)?;
                ("person", Some(parse(id)?), Some(role.to_owned()))
            }
            "covers" if key == "owned" => ("covers_owned", None, None),
            _ => return Err(invalid()),
        };
        Ok(Self {
            kind: Some(kind),
            id,
            role,
        })
    }

    /// Take a few playable examples, spreading the seeds across artists first.
    pub(in crate::http) async fn seeds(
        self,
        conn: &mut PgConnection,
        account: Uuid,
    ) -> sqlx::Result<Vec<Uuid>> {
        sqlx::query_scalar(concat!(
            "WITH fact_input(account,kind,id,role) AS (VALUES ($1::uuid,$2::text,$3::uuid,$4::text)),
             matches AS (",
            include_str!("music_fact_items.sql"),
            "), candidates AS (
                SELECT t.id FROM matches m JOIN entities t ON t.id=m.id AND t.kind='track'
                UNION SELECT t.id FROM matches m JOIN entities album ON album.id=m.id
                    AND album.kind='album' AND album.available
                    JOIN entities t ON t.parent_id=album.id AND t.library_id=album.library_id AND t.kind='track'
             ), picked AS (
                SELECT t.id, row_number() OVER (
                    PARTITION BY coalesce(album.parent_id,t.id) ORDER BY random()) AS place
                FROM candidates c JOIN entities t ON t.id=c.id AND t.available
                JOIN libraries l ON l.id=t.library_id AND l.kind='music' AND l.removed_at IS NULL
                JOIN library_access g ON g.library_id=l.id AND g.account_id=$1
                LEFT JOIN entities album ON album.id=t.parent_id
                WHERE EXISTS (SELECT FROM entity_files x JOIN library_files f ON f.id=x.file_id
                    AND f.class='primary' AND f.status='ok' WHERE x.entity_id=t.id)",
            crate::rights::age_open!("t", "$1"),
            ") SELECT id FROM picked ORDER BY place,random() LIMIT 4"
        ))
        .bind(account)
        .bind(self.kind)
        .bind(self.id)
        .bind(self.role)
        .fetch_all(conn)
        .await
    }
}
