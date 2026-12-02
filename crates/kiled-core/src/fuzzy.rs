//! Fuzzy matching for Quick Open and the Command Palette: the query's chars must appear in
//! order; matches at word starts, in a row, and in the file name rank higher.

/// How well `query` matches `candidate` (higher is better) and which char indices matched,
/// or `None` if it doesn't. Case is ignored; spaces in the query are ignored.
///
/// Scoring many candidates against one query? Prepare it once with [`Query::new`].
#[must_use]
pub fn score(query: &str, candidate: &str) -> Option<(i64, Vec<usize>)> {
    Query::new(query).score(candidate)
}

/// A query prepared once (spaces dropped, lowercased) to score many candidates with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    chars: Vec<char>,
}

impl Query {
    /// `query` prepared: spaces dropped, lowercased.
    #[must_use]
    pub fn new(query: &str) -> Self {
        Self {
            chars: query
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .flat_map(char::to_lowercase)
                .collect(),
        }
    }

    /// Whether the query is blank, so everything matches equally.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    /// As [`score`].
    #[must_use]
    pub fn score(&self, candidate: &str) -> Option<(i64, Vec<usize>)> {
        if self.chars.is_empty() {
            return Some((0, Vec::new()));
        }
        // Most candidates don't match at all: rule them out before allocating anything.
        if !is_subsequence(&self.chars, candidate) {
            return None;
        }
        let chars: Vec<char> = candidate.chars().collect();
        // Candidates are lowercased in full, as the query is (`İ` is two chars lowercase),
        // each lowercase char remembering the candidate char it came from.
        let lowered: Vec<(char, usize)> = chars
            .iter()
            .enumerate()
            .flat_map(|(index, ch)| ch.to_lowercase().map(move |lower| (lower, index)))
            .collect();
        // The file name is where a match counts most; try it alone first.
        let name_start = chars
            .iter()
            .rposition(|ch| *ch == '/')
            .map_or(0, |slash| slash + 1);
        let lowered_name = lowered.partition_point(|(_, index)| *index < name_start);
        let (alignments, in_name) = match aligned(&self.chars, &lowered, lowered_name) {
            Some(alignments) => (alignments, true),
            None => (aligned(&self.chars, &lowered, 0)?, false),
        };
        alignments
            .into_iter()
            .map(|positions| {
                let total = rate(&chars, &positions, name_start, in_name);
                (total, positions)
            })
            .max_by_key(|(total, _)| *total)
    }
}

/// Whether `query`'s chars appear in order in `candidate` lowercased.
fn is_subsequence(query: &[char], candidate: &str) -> bool {
    let mut wanted = query.iter().peekable();
    for lower in candidate.chars().flat_map(char::to_lowercase) {
        if wanted.peek() == Some(&&lower) {
            wanted.next();
            if wanted.peek().is_none() {
                return true;
            }
        }
    }
    wanted.peek().is_none()
}

/// The ways worth scoring to place `query` in `lowered` from `from` on, as candidate char
/// indices: the earliest match of each char after the last, and that same match pulled
/// together from its end backwards (so `ab` in `xaxab` can be 3 and 4, in a row, not 1 and 4); the better scoring wins.
fn aligned(query: &[char], lowered: &[(char, usize)], from: usize) -> Option<[Vec<usize>; 2]> {
    let mut forward = Vec::with_capacity(query.len());
    let mut at = from;
    for &wanted in query {
        let found = (at..lowered.len()).find(|&index| lowered[index].0 == wanted)?;
        forward.push(found);
        at = found + 1;
    }
    let mut backward = Vec::with_capacity(query.len());
    let mut at = forward.last().map_or(0, |last| last + 1);
    for &wanted in query.iter().rev() {
        let found = (from..at).rev().find(|&index| lowered[index].0 == wanted)?;
        backward.push(found);
        at = found;
    }
    backward.reverse();
    let to_chars = |positions: Vec<usize>| {
        let mut chars: Vec<usize> = positions
            .into_iter()
            .map(|index| lowered[index].1)
            .collect();
        chars.dedup();
        chars
    };
    Some([to_chars(forward), to_chars(backward)])
}

/// The score of a match at `positions` (candidate char indices, increasing).
fn rate(chars: &[char], positions: &[usize], name_start: usize, in_name: bool) -> i64 {
    let mut total: i64 = if in_name { 40 } else { 0 };
    let mut previous: Option<usize> = None;
    for &at in positions {
        let before = at.checked_sub(1).map(|index| chars[index]);
        let boundary = match before {
            None => true,
            Some(prev) => {
                matches!(prev, '/' | '_' | '-' | '.' | ' ')
                    || (prev.is_lowercase() && chars[at].is_uppercase())
            }
        };
        if boundary {
            total += 16;
        }
        match previous {
            Some(previous) if previous + 1 == at => total += 12,
            Some(previous) => {
                total -= i64::try_from((at - previous - 1).min(10)).unwrap_or(10);
            }
            None => total -= i64::try_from(at.saturating_sub(name_start).min(10)).unwrap_or(10),
        }
        previous = Some(at);
    }
    total - i64::try_from(chars.len() / 8).unwrap_or(0)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn rank<'a>(query: &str, candidates: &[&'a str]) -> Vec<&'a str> {
        let mut scored: Vec<(i64, &str)> = candidates
            .iter()
            .filter_map(|candidate| score(query, candidate).map(|(score, _)| (score, *candidate)))
            .collect();
        scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        scored.into_iter().map(|(_, candidate)| candidate).collect()
    }

    #[test]
    fn chars_must_appear_in_order() {
        assert!(score("mr", "src/main.rs").is_some());
        assert!(score("ms", "src/main.rs").is_some() && score("sm", "main.rs").is_none());
    }

    #[test]
    fn file_names_and_word_starts_should_rank_first() {
        assert_eq!(
            rank(
                "edit",
                &[
                    "src/editor.rs",
                    "docs/credits.md",
                    "crates/kiled/src/edit_element.rs"
                ]
            ),
            vec![
                "src/editor.rs",
                "crates/kiled/src/edit_element.rs",
                "docs/credits.md"
            ]
        );
    }

    #[test]
    fn camel_case_humps_should_count_as_word_starts() {
        let (with_humps, _) = score("ws", "WorkSpace.ts").unwrap();
        let (without, _) = score("ws", "wishes.ts").unwrap();
        assert!(with_humps > without);
    }

    #[test]
    fn positions_should_point_at_the_matched_chars() {
        assert_eq!(score("ab", "x/a_b").unwrap().1, vec![2, 4]);
    }

    #[test]
    fn candidates_should_be_lowercased_in_full() {
        assert_eq!(score("İ", "İstanbul.rs").map(|(_, at)| at), Some(vec![0]));
        assert!(score("i̇s", "İstanbul.rs").is_some());
    }

    #[test]
    fn a_run_in_a_row_should_beat_the_earliest_chars() {
        assert_eq!(score("ab", "xaxab").unwrap().1, vec![3, 4]);
        // A word start can still outrank a run.
        assert_eq!(score("ab", "a_xab").unwrap().1, vec![0, 4]);
    }

    #[test]
    fn a_prepared_query_should_score_as_score_does() {
        let query = Query::new(" Ed it ");
        assert_eq!(query.score("src/editor.rs"), score("edit", "src/editor.rs"));
        assert_eq!(Query::new("  ").score("x"), Some((0, Vec::new())));
    }
}
