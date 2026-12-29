//! Put files at the episodes that a list names, for a season whose numbers mean
//! something else than the files do. A move here is the one of a person: scans
//! keep it, watch marks go along, and the season page can undo it.

use std::{collections::BTreeMap, io::Read};

use anyhow::{Context, Result, bail};
use sqlx::PgPool;
use uuid::Uuid;

use super::numbering::{self, Move, Slot};

/// A line: file, season, episodes and, if there is one, the part.
fn line(text: &str) -> Option<Move> {
    let fields: Vec<&str> = text.split('\t').map(str::trim).collect();
    let (file, season, episodes, part) = match fields[..] {
        [file, season, episodes] => (file, season, episodes, None),
        [file, season, episodes, part] => (file, season, episodes, Some(part)),
        _ => return None,
    };
    Some(Move {
        file_id: file.parse().ok()?,
        to: Slot {
            season: season.parse().ok()?,
            episodes: episodes
                .split(',')
                .map(|n| n.trim().parse().ok())
                .collect::<Option<_>>()?,
        },
        part: match part {
            None | Some("") => None,
            Some(part) => Some(part.parse().ok()?),
        },
    })
}

fn numbers(slot: &Slot) -> String {
    let episodes: Vec<String> = slot.episodes.iter().map(|n| format!("E{n:02}")).collect();
    format!("S{:02}{}", slot.season, episodes.concat())
}

/// Take back the latest move of each season that these files were moved from,
/// exactly: places, watch marks, plays and list entries.
pub(super) async fn undo(pool: &PgPool, mut list: impl Read, apply: bool) -> Result<()> {
    let mut text = String::new();
    list.read_to_string(&mut text)?;
    let files: Vec<Uuid> = text
        .lines()
        .filter(|row| !row.trim().is_empty())
        .enumerate()
        .map(|(index, row)| {
            let id = row.split('\t').next().unwrap_or_default().trim();
            id.parse()
                .with_context(|| format!("line {} names no file", index + 1))
        })
        .collect::<Result<_>>()?;
    let seasons: Vec<Uuid> = sqlx::query_scalar(
        "SELECT DISTINCT (value::jsonb->'moved'->>'season')::uuid FROM library_files_details
         WHERE file_id=ANY($1) AND key='assigned' AND ordinal=0 AND value::jsonb ? 'moved'",
    )
    .bind(&files)
    .fetch_all(pool)
    .await?;
    let (mut moved, mut refused) = (0, 0);
    for id in seasons {
        let mut tx = pool.begin().await?;
        let season = numbering::season(&mut tx, id)
            .await?
            .context("the season is gone")?;
        let name = format!("{}, season {}", season.series_title, season.number);
        match numbering::undo(&mut tx, &season).await {
            Ok(done) => {
                if apply {
                    tx.commit().await?;
                } else {
                    tx.rollback().await?;
                }
                println!(
                    "{name}: {} files back, {} watch marks",
                    done.files.len(),
                    done.carried.progress
                );
                moved += done.files.len();
            }
            Err(numbering::Error::Refused(code)) => {
                tx.rollback().await?;
                println!("{name}: not undone, {code}");
                refused += 1;
            }
            Err(numbering::Error::Failed(error)) => return Err(error),
        }
    }
    println!(
        "{} {moved} files. {refused} seasons not undone",
        if apply {
            "Put back:"
        } else {
            "Would put back:"
        }
    );
    Ok(())
}

/// Each season moves as a whole or not at all.
pub(super) async fn run(pool: &PgPool, mut list: impl Read, apply: bool) -> Result<()> {
    let mut text = String::new();
    list.read_to_string(&mut text)?;
    let mut seasons: BTreeMap<Uuid, Vec<Move>> = BTreeMap::new();
    for (index, row) in text.lines().enumerate() {
        if row.trim().is_empty() {
            continue;
        }
        let item = line(row).with_context(|| format!("line {} is not a place", index + 1))?;
        let season: Option<Uuid> = sqlx::query_scalar(
            "SELECT e.parent_id FROM entity_files x JOIN entities e ON e.id=x.entity_id
             WHERE x.file_id=$1 AND e.kind='episode' ORDER BY e.id LIMIT 1",
        )
        .bind(item.file_id)
        .fetch_optional(pool)
        .await?
        .flatten();
        let Some(season) = season else {
            bail!("line {}: the file is at no episode", index + 1);
        };
        seasons.entry(season).or_default().push(item);
    }
    let (mut files, mut marks, mut plays, mut entries, mut refused) = (0, 0, 0, 0, 0);
    for (id, moves) in &seasons {
        let mut tx = pool.begin().await?;
        let season = numbering::season(&mut tx, *id)
            .await?
            .context("the season is gone")?;
        let name = format!("{}, season {}", season.series_title, season.number);
        let done = match numbering::apply(&mut tx, &season, moves).await {
            Ok(done) => done,
            Err(numbering::Error::Refused(code)) => {
                tx.rollback().await?;
                println!("{name}: not moved, {code}");
                refused += 1;
                continue;
            }
            Err(numbering::Error::Failed(error)) => return Err(error),
        };
        if apply {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        println!(
            "{name}: {} files, {} watch marks, {} plays, {} list entries",
            done.files.len(),
            done.carried.progress,
            done.carried.plays,
            done.carried.list_items
        );
        for file in &done.files {
            println!(
                "  {}\t{} -> {}",
                file.file_id,
                numbers(&file.from),
                numbers(&file.to)
            );
        }
        files += done.files.len();
        marks += done.carried.progress;
        plays += done.carried.plays;
        entries += done.carried.list_items;
    }
    println!(
        "{} {files} files, with {marks} watch marks, {plays} plays and {entries} list entries. {refused} seasons not moved",
        if apply { "Moved:" } else { "Would move:" }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_names_a_file_and_its_place() {
        let id = "01a295a7-82a6-75ca-9a9f-6c17472a0ab1";
        let place = |rest: &str| line(&format!("{id}\t{rest}")).map(|m| (numbers(&m.to), m.part));
        assert_eq!(place("3\t4"), Some(("S03E04".into(), None)));
        assert_eq!(place("3\t1,2\t"), Some(("S03E01E02".into(), None)));
        assert_eq!(place("3\t1\t2"), Some(("S03E01".into(), Some(2))));
        for wrong in ["3", "3\t", "3\tone", "x\t1", "3\t1\t2\t3"] {
            assert_eq!(place(wrong), None, "{wrong}");
        }
        assert!(line("no-id\t1\t1").is_none());
    }
}
