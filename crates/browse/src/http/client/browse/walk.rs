//! One page of a filtered list of songs, found from the front of the list.
//!
//! The usual statement finds every match, to count them and to place the
//! letters. For a common format that is most of the library. A page alone needs
//! only the first matches in order.

use super::*;
use ::server::http::client::browse::filters;
use std::collections::HashMap;

/// Songs looked at in each library. When they do not fill the page, matches are
/// rare and the statement for the whole list is quick.
const WINDOW: i64 = 5_000;
/// Rows read past the page, for the copies that fall out of it.
const SPARE: usize = 100;
/// With fewer songs, albums and artists of a genre or a format than this, a
/// window of a large library does not fill a page.
const FEW: i64 = 500;
/// Pages that end after this many songs are read with the whole list.
const DEEPEST: usize = 1_000;

/// What the walk reads of a list, besides its filters.
pub(super) struct Walk<'a> {
    pub(super) user: Uuid,
    pub(super) libs: &'a [Uuid],
    pub(super) copies: &'a copies::Copies,
    /// A column of the song `b` that an index has in order.
    pub(super) key: &'static str,
    pub(super) order: Direction,
}

impl Walk<'_> {
    /// The songs from `offset`, one more than `limit`. `None` when the walk
    /// cannot tell: the whole list has the answer.
    pub(super) async fn page(
        &self,
        pool: &PgPool,
        filters: &filters::LibraryFilters,
        offset: usize,
        limit: usize,
    ) -> Result<Option<Vec<Uuid>>, ApiError> {
        let end = offset.saturating_add(limit) + 1;
        if end > DEEPEST || self.libs.is_empty() {
            return Ok(None);
        }
        if self.rare(pool, filters).await? {
            return Ok(None);
        }
        let want = end + SPARE;
        let (key, order) = (self.key, self.order.sql());
        let mut sql =
            QueryBuilder::new("SELECT x.library_id,x.id,dense_rank() OVER (ORDER BY x.sort_key");
        sql.push(order)
            .push(") AS place FROM unnest(")
            .push_bind(self.libs)
            .push(
                "::uuid[]) lib(id) CROSS JOIN LATERAL (
                SELECT b.library_id,b.id,b.sort_key FROM (
                    SELECT b.library_id,b.id,b.parent_id,",
            )
            .push(key)
            .push(
                " AS sort_key FROM entities b
                    WHERE b.available AND b.library_id=lib.id AND b.kind='track'",
            )
            .push(self.copies.age_condition("b"))
            .push(" ORDER BY ")
            .push(key)
            .push(order)
            .push(",b.id")
            .push(order)
            .push(" LIMIT ")
            .push_bind(WINDOW)
            .push(") b WHERE true");
        filters.apply_to_each_song(&mut sql, self.user, self.libs);
        sql.push(" ORDER BY b.sort_key")
            .push(order)
            .push(",b.id")
            .push(order)
            .push(" LIMIT ")
            .push_bind(want as i64)
            .push(") x ORDER BY place,x.id")
            .push(order);
        let mut tx = filters::transaction(pool).await?;
        let mut rows: Vec<(Uuid, Uuid, i64)> = sql.build_query_as().fetch_all(&mut *tx).await?;
        let mut found: HashMap<Uuid, usize> = HashMap::new();
        for (library, ..) in &rows {
            *found.entry(*library).or_default() += 1;
        }
        // A library with few matches can have more behind the window, unless the
        // window held all its songs. A library of films has none at all.
        let short: Vec<Uuid> = (self.libs.iter().copied())
            .filter(|id| found.get(id).is_none_or(|n| *n < want))
            .collect();
        if short.len() == self.libs.len() {
            return Ok(None);
        }
        if !short.is_empty() {
            let more: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT FROM unnest($1::uuid[]) lib(id)
                    WHERE (SELECT count(*) FROM (
                        SELECT FROM entities b WHERE b.available AND b.library_id=lib.id
                            AND b.kind='track' LIMIT $2) songs)>=$2)",
            )
            .bind(short)
            .bind(WINDOW)
            .fetch_one(&mut *tx)
            .await?;
            if more {
                return Ok(None);
            }
        }
        rows.truncate(want);
        let mut songs: Vec<(i64, Uuid)> = rows.into_iter().map(|(_, id, at)| (at, id)).collect();
        let last = songs.last().map_or(0, |(at, _)| *at);

        // A copy stands for the shown song only when that one does not match
        // itself, and then the first of the copies does. As `group_matches`.
        let grouped: Vec<Uuid> = songs
            .iter()
            .filter(|(_, id)| self.copies.primary(*id) != *id)
            .flat_map(|(_, id)| self.copies.members(*id))
            .collect();
        if !grouped.is_empty() {
            let mut sql = QueryBuilder::new("SELECT b.id FROM entities b");
            scope(&mut sql, self.libs, &["track"], self.copies);
            sql.push(" AND b.id=ANY(").push_bind(grouped).push(")");
            filters.apply_to_each_song(&mut sql, self.user, self.libs);
            let matching: HashSet<Uuid> = sql
                .build_query_scalar()
                .fetch_all(&mut *tx)
                .await?
                .into_iter()
                .collect();
            songs.retain_mut(|(_, id)| {
                let shown = self.copies.primary(*id);
                if shown == *id {
                    return true;
                }
                let first = (self.copies.members(*id).into_iter())
                    .filter(|copy| matching.contains(copy))
                    .min();
                let stands = !matching.contains(&shown) && first == Some(*id);
                *id = shown;
                stands
            });
            // Songs with the same key go by the ID that is shown.
            songs.sort_by(|a, b| {
                a.0.cmp(&b.0).then(match self.order {
                    Direction::Asc => a.1.cmp(&b.1),
                    Direction::Desc => b.1.cmp(&a.1),
                })
            });
        }
        tx.commit().await?;
        // More songs with the last key can follow, and one could belong before.
        if songs.get(end - 1).is_none_or(|(at, _)| *at >= last) {
            return Ok(None);
        }
        Ok(Some(
            songs
                .into_iter()
                .skip(offset)
                .take(limit + 1)
                .map(|(_, id)| id)
                .collect(),
        ))
    }

    /// Whether a genre or a format is so rare that the walk would be for nothing.
    async fn rare(&self, pool: &PgPool, filters: &filters::LibraryFilters) -> sqlx::Result<bool> {
        let mut sql = QueryBuilder::new("SELECT (false");
        if !filters.push_few(&mut sql, FEW) {
            return Ok(false);
        }
        sql.push(
            ") AND (SELECT coalesce(sum(items),0) FROM library_deltas
                WHERE measure='titles' AND kind='track' AND library_id=ANY(",
        )
        .push_bind(self.libs)
        .push("))>")
        .push_bind(WINDOW);
        sql.build_query_scalar().fetch_one(pool).await
    }
}
