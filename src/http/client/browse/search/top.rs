//! The one result that a search over everything begins with, and how well each
//! group answers. A result counts only when its name fits the question: a hit
//! through a cast member or a description never leads.
use super::*;
use std::collections::HashMap;

/// How a name fits the question, weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Fit {
    /// The name holds every word, one of them only inside a word of its own.
    Inside = 1,
    /// Every word starts a word of the name.
    Starts = 2,
    /// Every word is a word of the name.
    Words = 3,
    /// The name is the question.
    Equal = 4,
}

/// The words of a folded text without punctuation, and without a leading "the".
fn words(text: &str) -> Vec<String> {
    let text = matching::loose(text);
    let mut words: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
    if words.len() > 1 && words[0] == "the" {
        words.remove(0);
    }
    words
}

fn fit_spelling(asked: &[String], name: &str) -> Option<Fit> {
    let name = words(name);
    if asked.is_empty() || name.is_empty() {
        return None;
    }
    let every = |holds: fn(&str, &str) -> bool| {
        asked
            .iter()
            .all(|word| name.iter().any(|of_name| holds(of_name, word)))
    };
    if asked.concat() == name.concat() {
        Some(Fit::Equal)
    } else if every(|of_name, word| of_name == word) {
        Some(Fit::Words)
    } else if every(|of_name, word| of_name.starts_with(word)) {
        Some(Fit::Starts)
    } else if every(|of_name, word| of_name.contains(word)) {
        Some(Fit::Inside)
    } else {
        None
    }
}

/// Both texts are folded as the search folds them: case and accents are gone.
fn fit(question: &str, name: &str) -> Option<Fit> {
    let asked = words(question);
    // Some names write a letter as a sign, as "P!nk" and "Ke$ha".
    fit_spelling(&asked, name).max(fit_spelling(
        &asked,
        &name.replace('!', "i").replace('$', "s"),
    ))
}

/// What says how well known a result is, and how much of it the library has.
#[derive(Clone, Copy, Default)]
struct Known {
    /// Votes for a film or series.
    votes: Option<i64>,
    /// The stored 0 to 100: popularity of an artist, the rating of a title.
    rating: Option<i32>,
    artist: bool,
    /// Songs, episodes or titles that the library has of it.
    amount: i64,
}

/// The fit decides first. Among equal fits, how well known it is, then how much
/// of it there is.
fn score(fit: Fit, known: Known) -> i32 {
    let rating = i64::from(known.rating.unwrap_or(0).clamp(0, 100));
    let fame = match known.votes {
        Some(votes) => (((votes.max(0) + 1) as f64).log10() * 145.0) as i64,
        None if known.artist && known.rating.is_some() => rating * 9,
        // Many a composer has no popularity, and is known by the songs here.
        None if known.artist => 300 + known.amount.clamp(0, 75) * 8,
        // A rating alone says how good a title is, hardly how well known.
        None => rating * 3,
    };
    let amount = (((known.amount.max(0) + 1) as f64).log2() * 10.0) as i64;
    fit as i32 * 1000 + fame.min(899) as i32 + amount.min(99) as i32
}

#[derive(Serialize, JsonSchema, Clone)]
pub(super) struct TopHit {
    /// The group of the result, as in the sections.
    pub(super) group: &'static str,
    /// The item, the person, the collection or the playlist. An item is also in
    /// the shelf `top`.
    pub(super) id: String,
    pub(super) score: i32,
}

/// The best hit of each group of one search.
#[derive(Default)]
pub(super) struct Ranking {
    hits: Vec<TopHit>,
    /// One or two letters start far too many names to say which is meant.
    short: bool,
}

impl Ranking {
    pub(super) fn best(&self, group: &str) -> Option<&TopHit> {
        self.hits.iter().find(|hit| hit.group == group)
    }

    /// The best of all. Of two alike, the group that was added first.
    pub(super) fn top(&self) -> Option<TopHit> {
        let best = self.hits.iter().rev().max_by_key(|hit| hit.score)?;
        let whole = best.score >= Fit::Equal as i32 * 1000;
        (whole || !self.short).then(|| best.clone())
    }

    fn add(&mut self, group: &'static str, id: String, score: i32) {
        match self.hits.iter_mut().find(|hit| hit.group == group) {
            Some(hit) if hit.score >= score => {}
            Some(hit) => *hit = TopHit { group, id, score },
            None => self.hits.push(TopHit { group, id, score }),
        }
    }
}

/// A result of a group that is judged by its name.
pub(super) enum Candidate<'a> {
    Item(Uuid),
    Person(&'a PersonHit),
    Collection(&'a CollectionHit),
    Playlist(&'a PlaylistHit),
}

#[derive(sqlx::FromRow)]
struct Named {
    id: Uuid,
    name: String,
    votes: Option<i64>,
    rating: Option<i32>,
    artist: bool,
    amount: i64,
}

/// Judge the candidates, in the order of the groups. The ids of items come
/// from the search, which has applied the rights and the age limit.
pub(super) async fn rank(
    pool: &PgPool,
    question: &str,
    candidates: &[(&'static str, Candidate<'_>)],
) -> sqlx::Result<Ranking> {
    let mut items = Vec::new();
    let mut names = vec![question.to_string()];
    for (_, candidate) in candidates {
        match candidate {
            Candidate::Item(id) => items.push(*id),
            Candidate::Person(person) => names.push(person.name.clone()),
            Candidate::Collection(collection) => names.push(collection.name.clone()),
            Candidate::Playlist(playlist) => names.push(playlist.name.clone()),
        }
    }
    let named = sqlx::query_as::<_, Named>(
        "SELECT b.id,heya_search_fold(coalesce(b.display_title,b.title)) AS name,
                (SELECT d.value::bigint FROM entities_details d WHERE d.entity_id=b.id
                    AND d.key='rating_votes' AND d.ordinal=0 AND d.value~'^[0-9]{1,15}$') AS votes,
                b.rating::int AS rating,b.kind='artist' AS artist,
                CASE b.kind
                    -- Its own songs, or those that credit it, if there are more.
                    WHEN 'artist' THEN greatest(
                        (SELECT count(*) FROM entities a JOIN entities t ON t.parent_id=a.id
                            WHERE a.parent_id=b.id AND t.kind='track' AND t.available),
                        (SELECT count(DISTINCT m.entity_id) FROM music_contributors m
                            WHERE m.artist_id=b.id))
                    WHEN 'series' THEN (SELECT count(*) FROM entities s JOIN entities e ON e.parent_id=s.id
                        WHERE s.parent_id=b.id AND e.kind='episode' AND e.available)
                    WHEN 'album' THEN (SELECT count(*) FROM entities t
                        WHERE t.parent_id=b.id AND t.kind='track' AND t.available)
                    ELSE 1 END AS amount
         FROM entities b WHERE b.id=ANY($1)",
    )
    .bind(&items)
    .fetch_all(pool);
    let folded = sqlx::query_scalar::<_, String>(
        "SELECT heya_search_fold(x) FROM unnest($1::text[]) WITH ORDINALITY u(x,n) ORDER BY n",
    )
    .bind(&names)
    .fetch_all(pool);
    let (named, folded) = tokio::try_join!(named, folded)?;
    let named: HashMap<Uuid, Named> = named.into_iter().map(|row| (row.id, row)).collect();
    let mut folded = folded.into_iter();
    let question = folded.next().unwrap_or_default();
    let mut ranking = Ranking {
        short: words(&question).concat().chars().count() < 3,
        ..Ranking::default()
    };
    for (group, candidate) in candidates {
        let (id, name, known) = match candidate {
            Candidate::Item(id) => {
                let Some(row) = named.get(id) else { continue };
                let known = Known {
                    votes: row.votes,
                    rating: row.rating,
                    artist: row.artist,
                    amount: row.amount,
                };
                (id.to_string(), row.name.clone(), known)
            }
            Candidate::Person(person) => {
                // Ten titles or more weigh as much as the rating of a title can.
                let known = Known {
                    votes: None,
                    rating: Some(person.titles.clamp(0, 30) as i32 * 10),
                    amount: person.titles,
                    ..Known::default()
                };
                (person.id.clone(), folded.next().unwrap_or_default(), known)
            }
            Candidate::Collection(collection) => {
                let known = Known {
                    amount: collection.count,
                    ..Known::default()
                };
                (
                    collection.id.clone(),
                    folded.next().unwrap_or_default(),
                    known,
                )
            }
            Candidate::Playlist(playlist) => {
                let known = Known {
                    amount: playlist.count,
                    ..Known::default()
                };
                (
                    playlist.id.to_string(),
                    folded.next().unwrap_or_default(),
                    known,
                )
            }
        };
        if let Some(fit) = fit(&question, &name) {
            ranking.add(group, id, score(fit, known));
        }
    }
    Ok(ranking)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_fits_as_a_whole_by_its_words_or_not_at_all() {
        let bach = "johann sebastian bach";
        assert_eq!(fit("bach", "bach"), Some(Fit::Equal));
        assert_eq!(fit("bach", bach), Some(Fit::Words));
        assert_eq!(fit("bach", "the bachelor"), Some(Fit::Starts));
        assert_eq!(fit("bach", "offenbach"), Some(Fit::Inside));
        // A film that holds the word only in its description or cast.
        assert_eq!(fit("bach", "bride hard"), None);
        assert_eq!(fit("abba", "abba"), Some(Fit::Equal));
        assert_eq!(fit("the office", "the office"), Some(Fit::Equal));
        assert_eq!(fit("office", "the office"), Some(Fit::Equal));
        assert_eq!(fit("the office", "office space"), Some(Fit::Words));
        assert_eq!(fit("star wars", "star wars"), Some(Fit::Equal));
        assert_eq!(fit("starwars", "star wars"), Some(Fit::Equal));
        assert_eq!(
            fit("star wars", "star wars: the clone wars"),
            Some(Fit::Words)
        );
        assert_eq!(fit("prince", "princess mononoke"), Some(Fit::Starts));
        assert_eq!(fit("pink", "p!nk"), Some(Fit::Equal));
        assert_eq!(fit("p!nk", "p!nk"), Some(Fit::Equal));
        assert_eq!(fit("queen", "queens of the stone age"), Some(Fit::Starts));
        assert_eq!(fit("heist", "ocean's eleven"), None);
    }

    #[test]
    fn one_or_two_letters_lead_only_to_a_name_that_is_them() {
        let mut ranking = Ranking {
            short: true,
            ..Ranking::default()
        };
        ranking.add("episodes", "a".into(), score(Fit::Words, Known::default()));
        assert!(ranking.top().is_none());
        ranking.add("music", "b".into(), score(Fit::Equal, Known::default()));
        assert_eq!(ranking.top().map(|hit| hit.id), Some("b".into()));
    }

    #[test]
    fn the_fit_decides_before_fame_and_fame_before_amount() {
        let votes = |votes| Known {
            votes: Some(votes),
            amount: 1,
            ..Known::default()
        };
        let artist = |rating, amount| Known {
            rating: Some(rating),
            artist: true,
            amount,
            ..Known::default()
        };
        assert!(score(Fit::Equal, Known::default()) > score(Fit::Words, votes(2_000_000)));
        assert!(score(Fit::Words, Known::default()) > score(Fit::Starts, artist(100, 900)));
        // The artist Queen before a little known film of that name.
        assert!(score(Fit::Equal, artist(94, 420)) > score(Fit::Equal, votes(800)));
        // Star Wars, of two films of one name the well known one.
        assert!(score(Fit::Equal, votes(1_500_000)) > score(Fit::Equal, votes(900)));
        assert!(score(Fit::Equal, artist(89, 990)) > score(Fit::Equal, artist(89, 0)));
    }
}
