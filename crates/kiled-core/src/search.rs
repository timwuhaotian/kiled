//! Find and replace within a document: literal or regex, with or without case, whole
//! words or not. Every mode compiles to one `regex`, which folds case by Unicode's rules
//! instead of lowercasing text (which can change its length and so its offsets).

use std::ops::Range;

use regex::{CaptureLocations, Regex, RegexBuilder};
use ropey::Rope;

use crate::text::is_word_char;

/// At most this many matches are highlighted and counted; a count beyond it shows as
/// "10000+". Replace All isn't capped.
pub const MATCH_LIMIT: usize = 10_000;

/// What to look for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    /// The text typed.
    pub text: String,
    /// Match case.
    pub case_sensitive: bool,
    /// Match whole words only.
    pub whole_word: bool,
    /// `text` is a regular expression.
    pub regex: bool,
}

impl Query {
    /// The query compiled, or why it doesn't compile. An empty query finds nothing.
    ///
    /// A whole-word literal only needs a word boundary on an edge that is a word char, as
    /// VS Code has it: whole word `-foo` matches in `a -foo b`. A regex's edges aren't known
    /// until it matches, so here it is wrapped in `\b…\b`; [`Self::compiled`] checks the
    /// matched edges instead.
    ///
    /// # Errors
    /// If `text` is an invalid regular expression.
    pub fn compile(&self) -> Result<Option<Regex>, String> {
        self.build(true)
    }

    /// The query compiled for the find bar: matched, counted and replaced the way VS Code
    /// does, from one compile.
    ///
    /// # Errors
    /// If `text` is an invalid regular expression.
    pub fn compiled(&self) -> Result<Option<Compiled>, String> {
        let word_check = self.whole_word && self.regex;
        Ok(self.build(!word_check)?.map(|regex| Compiled {
            locations: regex.capture_locations(),
            // `\B` and the like match nothing between two word chars, and they match the
            // empty text too: a regex that doesn't can't match anywhere inside a word but
            // with a word char.
            word_skip: word_check && !regex.is_match(""),
            regex,
            is_regex: self.regex,
            word_check,
        }))
    }

    fn build(&self, word_guards: bool) -> Result<Option<Regex>, String> {
        if self.text.is_empty() {
            return Ok(None);
        }
        let pattern = if self.regex {
            self.text.clone()
        } else {
            regex::escape(&self.text)
        };
        let pattern = match (self.whole_word && word_guards, self.regex) {
            (false, _) => pattern,
            (true, true) => format!(r"\b(?:{pattern})\b"),
            (true, false) => {
                let guard = |ch: Option<char>| {
                    if ch.is_some_and(is_word_char) {
                        r"\b"
                    } else {
                        ""
                    }
                };
                format!(
                    "{}{pattern}{}",
                    guard(self.text.chars().next()),
                    guard(self.text.chars().next_back())
                )
            }
        };
        RegexBuilder::new(&pattern)
            .case_insensitive(!self.case_sensitive)
            .multi_line(true)
            .build()
            .map(Some)
            .map_err(|err| err.to_string())
    }
}

/// A [`Query`] compiled once, to find with and replace with as often as needed.
#[derive(Clone, Debug)]
pub struct Compiled {
    regex: Regex,
    is_regex: bool,
    /// A whole-word regex: each match's edges are checked against its neighbours.
    word_check: bool,
    /// A whole-word regex that can't match empty inside a word: after a match joined to
    /// the word before it, the rest of that word can be skipped.
    word_skip: bool,
    /// Reused for each replacement's groups, so Replace All doesn't allocate per match.
    locations: CaptureLocations,
}

impl Compiled {
    /// The regex as compiled.
    #[must_use]
    pub fn regex(&self) -> &Regex {
        &self.regex
    }

    /// Every match in `rope`, as char ranges, up to [`MATCH_LIMIT`]. A regex may match
    /// nothing at all, as `^` does at each line start; those count too.
    #[must_use]
    pub fn find_all(&self, rope: &Rope) -> Vec<Range<usize>> {
        let haystack = rope.to_string();
        let mut chars = CharCounter::new(&haystack);
        let mut found = Vec::new();
        self.each_match(&haystack, |bytes| {
            found.push(chars.at(bytes.start)..chars.at(bytes.end));
            found.len() < MATCH_LIMIT
        });
        found
    }

    /// What replaces the match at `found` (chars, as [`Self::find_all`] gave it): the
    /// template itself, or for a regex the template expanded from the match's groups, read
    /// in its place in the whole text so assertions such as `\b` see its neighbours.
    #[must_use]
    pub fn replacement(&mut self, rope: &Rope, found: &Range<usize>, template: &str) -> String {
        if !self.is_regex {
            return template.to_owned();
        }
        let haystack = rope.to_string();
        let start = rope.char_to_byte(found.start.min(rope.len_chars()));
        let template = Template::parse(template, self.regex.captures_len());
        self.expand_at(&haystack, start, &template)
            .unwrap_or_else(|| template.expand(|_| None))
    }

    /// Every match in `rope` with what replaces it, with no [`MATCH_LIMIT`]: Replace All
    /// replaces all.
    #[must_use]
    pub fn replace_all(&mut self, rope: &Rope, template: &str) -> Vec<(Range<usize>, String)> {
        let haystack = rope.to_string();
        let mut chars = CharCounter::new(&haystack);
        let mut starts = Vec::new();
        self.each_match(&haystack, |bytes| {
            starts.push(bytes);
            true
        });
        let parsed = self
            .is_regex
            .then(|| Template::parse(template, self.regex.captures_len()));
        starts
            .into_iter()
            .map(|bytes| {
                let text = match &parsed {
                    Some(parsed) => self
                        .expand_at(&haystack, bytes.start, parsed)
                        .unwrap_or_else(|| parsed.expand(|_| None)),
                    None => template.to_owned(),
                };
                (chars.at(bytes.start)..chars.at(bytes.end), text)
            })
            .collect()
    }

    /// The template filled in from the match starting at byte `start` of `haystack`.
    fn expand_at(&mut self, haystack: &str, start: usize, template: &Template) -> Option<String> {
        let found = self
            .regex
            .captures_read_at(&mut self.locations, haystack, start)?;
        if found.start() != start {
            return None;
        }
        let locations = &self.locations;
        Some(template.expand(|group| {
            locations
                .get(group)
                .map(|(start, end)| &haystack[start..end])
        }))
    }

    /// Calls `f` with each match's byte range, in order, until it returns `false`.
    ///
    /// As `find_iter`, an empty match right where the last match ended is skipped, and the
    /// search moves on a char after an empty match. A whole-word regex match whose edge is a
    /// word char next to another word char is rejected, and the search retries a char
    /// later (so a rejected match can't hide a good one that overlaps it). One joined to
    /// the word before it retries past that word instead: every match starting inside it
    /// would be joined too, and trying each would take time growing with the word's square.
    fn each_match(&self, haystack: &str, mut f: impl FnMut(Range<usize>) -> bool) {
        let mut at = 0;
        let mut last_end = None;
        while let Some(found) = self.regex.find_at(haystack, at) {
            let range = found.range();
            let skip = (range.is_empty() && last_end == Some(range.end))
                || (self.word_check && !whole_word_at(haystack, &range));
            if skip && self.word_skip && joined_before(haystack, &range) {
                at = haystack[range.start..]
                    .find(|ch| !is_word_char(ch))
                    .map_or(haystack.len(), |offset| range.start + offset);
                continue;
            }
            if skip {
                match next_char(haystack, range.start) {
                    Some(next) => at = next,
                    None => break,
                }
                continue;
            }
            last_end = Some(range.end);
            if !f(range.clone()) {
                break;
            }
            at = if range.is_empty() {
                match next_char(haystack, range.end) {
                    Some(next) => next,
                    None => break,
                }
            } else {
                range.end
            };
        }
    }
}

/// Whether `range` of `haystack` stands as a whole word: each of its edges is either not a
/// word char or has no word char beside it (VS Code's word-separator rule).
fn whole_word_at(haystack: &str, range: &Range<usize>) -> bool {
    let matched = &haystack[range.clone()];
    let joined = |edge: Option<char>, beside: Option<char>| {
        edge.is_some_and(is_word_char) && beside.is_some_and(is_word_char)
    };
    !joined(
        matched.chars().next(),
        haystack[..range.start].chars().next_back(),
    ) && !joined(
        matched.chars().next_back(),
        haystack[range.end..].chars().next(),
    )
}

/// Whether `range` of `haystack` starts with a word char that follows another.
fn joined_before(haystack: &str, range: &Range<usize>) -> bool {
    haystack[range.clone()]
        .chars()
        .next()
        .is_some_and(is_word_char)
        && haystack[..range.start]
            .chars()
            .next_back()
            .is_some_and(is_word_char)
}

/// The byte offset just past the char at `byte`, or `None` at the end.
fn next_char(text: &str, byte: usize) -> Option<usize> {
    text[byte..].chars().next().map(|ch| byte + ch.len_utf8())
}

/// Every match in `rope`, as char ranges, up to [`MATCH_LIMIT`]. Empty matches (a regex such
/// as `^`) count too.
#[must_use]
pub fn find_all(rope: &Rope, regex: &Regex) -> Vec<Range<usize>> {
    let compiled = Compiled {
        locations: regex.capture_locations(),
        regex: regex.clone(),
        is_regex: true,
        word_check: false,
        word_skip: false,
    };
    compiled.find_all(rope)
}

/// What replaces `matched`: `template` itself, or for a regex its VS Code-style groups
/// (`$1`, `$&`) and escapes (`\n`, `\t`) filled in from the match. The match is read on its
/// own, without its neighbours; [`Compiled::replacement`] reads it in place.
#[must_use]
pub fn replacement(regex: &Regex, is_regex: bool, matched: &str, template: &str) -> String {
    if !is_regex {
        return template.to_owned();
    }
    let parsed = Template::parse(template, regex.captures_len());
    match regex.captures(matched) {
        Some(captures) => parsed.expand(|group| captures.get(group).map(|found| found.as_str())),
        None => template.to_owned(),
    }
}

/// A regex replacement template, read the way VS Code reads one: `$1`–`$99` are groups,
/// `$&` and `$0` the whole match, `$$` a dollar, `\n` a newline, `\t` a tab and `\\` a
/// backslash. Anything else is literal, including `$5` when there is no group 5, so `$1px`
/// is group 1 then "px".
#[derive(Debug, PartialEq, Eq)]
struct Template(Vec<Piece>);

#[derive(Debug, PartialEq, Eq)]
enum Piece {
    Text(String),
    Group(usize),
}

impl Template {
    /// `groups` is how many groups the regex has, counting the whole match as group 0.
    fn parse(template: &str, groups: usize) -> Self {
        let mut pieces = Vec::new();
        let mut text = String::new();
        let mut chars = template.chars().peekable();
        while let Some(ch) = chars.next() {
            let group = match (ch, chars.peek().copied()) {
                ('$', Some('$')) => {
                    chars.next();
                    text.push('$');
                    None
                }
                ('$', Some('&')) => {
                    chars.next();
                    Some(0)
                }
                ('$', Some(first @ '0'..='9')) => {
                    let one = first as usize - '0' as usize;
                    let mut ahead = chars.clone();
                    ahead.next();
                    // A second digit belongs to the group only if that group exists, so
                    // `$10` is group 1 then "0" in a regex with fewer than ten groups.
                    let two = ahead
                        .next()
                        .and_then(|second| second.to_digit(10))
                        .map(|second| one * 10 + second as usize)
                        .filter(|two| *two < groups);
                    match two {
                        Some(two) => {
                            chars.next();
                            chars.next();
                            Some(two)
                        }
                        None if one < groups => {
                            chars.next();
                            Some(one)
                        }
                        None => {
                            text.push('$');
                            None
                        }
                    }
                }
                ('\\', Some(escaped @ ('n' | 't' | '\\'))) => {
                    chars.next();
                    text.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        _ => '\\',
                    });
                    None
                }
                _ => {
                    text.push(ch);
                    None
                }
            };
            if let Some(group) = group {
                if !text.is_empty() {
                    pieces.push(Piece::Text(std::mem::take(&mut text)));
                }
                pieces.push(Piece::Group(group));
            }
        }
        if !text.is_empty() {
            pieces.push(Piece::Text(text));
        }
        Self(pieces)
    }

    /// The template with each group's text from `group` (empty if it didn't take part).
    fn expand<'a>(&self, group: impl Fn(usize) -> Option<&'a str>) -> String {
        let mut out = String::new();
        for piece in &self.0 {
            match piece {
                Piece::Text(text) => out.push_str(text),
                Piece::Group(index) => out.push_str(group(*index).unwrap_or_default()),
            }
        }
        out
    }
}
/// Converts increasing byte offsets of one string to char offsets in a single pass.
struct CharCounter<'a> {
    text: &'a str,
    byte: usize,
    chars: usize,
}

impl<'a> CharCounter<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            chars: 0,
        }
    }

    fn at(&mut self, byte: usize) -> usize {
        if byte < self.byte {
            self.byte = 0;
            self.chars = 0;
        }
        self.chars += self.text[self.byte..byte].chars().count();
        self.byte = byte;
        self.chars
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(text: &str, query: &Query) -> Vec<Range<usize>> {
        let regex = query.compile().unwrap().unwrap();
        find_all(&Rope::from(text), &regex)
    }

    fn literal(text: &str) -> Query {
        Query {
            text: text.into(),
            ..Query::default()
        }
    }

    #[test]
    fn literal_search_should_ignore_case_and_escape_specials_by_default() {
        assert_eq!(find("A.b a.B axb", &literal("a.b")), vec![0..3, 4..7]);
    }

    #[test]
    fn whole_words_and_case_should_narrow_the_matches() {
        let query = Query {
            whole_word: true,
            case_sensitive: true,
            ..literal("foo")
        };
        assert_eq!(find("foo foobar Foo foo", &query), vec![0..3, 15..18]);
    }

    #[test]
    fn matches_should_be_char_offsets_after_wide_text() {
        assert_eq!(find("中文 x 中文 x", &literal("x")), vec![3..4, 8..9]);
    }

    #[test]
    fn a_bad_regex_should_say_why() {
        let query = Query {
            regex: true,
            ..literal("(")
        };
        assert!(query.compile().is_err());
    }

    #[test]
    fn regex_replacement_should_fill_in_groups() {
        let query = Query {
            regex: true,
            ..literal(r"(\w+)=(\w+)")
        };
        let regex = query.compile().unwrap().unwrap();
        assert_eq!(replacement(&regex, true, "a=b", "$2=$1"), "b=a");
    }

    fn regex(text: &str) -> Query {
        Query {
            regex: true,
            ..literal(text)
        }
    }

    fn replace_all(text: &str, query: &Query, template: &str) -> String {
        let rope = Rope::from(text);
        let mut compiled = query.compiled().unwrap().unwrap();
        let mut out = text.to_owned();
        let changes = compiled.replace_all(&rope, template);
        for (range, with) in changes.into_iter().rev() {
            let start = rope.char_to_byte(range.start);
            let end = rope.char_to_byte(range.end);
            out.replace_range(start..end, &with);
        }
        out
    }

    #[test]
    fn replacement_groups_should_see_the_text_around_the_match() {
        assert_eq!(replace_all("foo", &regex(r"\B(o)"), "[$1]"), "f[o][o]");
        assert_eq!(replace_all("hello", &regex(r"(\w+)\B"), "[$1]"), "[hell]o");
    }

    #[test]
    fn dollar_group_followed_by_letters_should_expand() {
        assert_eq!(replace_all("10 20", &regex(r"(\d+)"), "$1px"), "10px 20px");
    }

    #[test]
    fn templates_should_read_as_vs_code_reads_them() {
        let query = regex(r"(a)(b)");
        assert_eq!(replace_all("ab", &query, r"$2$1"), "ba");
        assert_eq!(replace_all("ab", &query, r"<$&|$0>"), "<ab|ab>");
        assert_eq!(replace_all("ab", &query, r"$$1 $5 $"), "$1 $5 $");
        assert_eq!(replace_all("ab", &query, r"$1\n$2\t\\\x"), "a\nb\t\\\\x");
        assert_eq!(replace_all("ab", &query, "$10"), "a0");
        assert_eq!(replace_all("a.b", &literal("."), r"$&\n"), r"a$&\nb");
    }

    #[test]
    fn replace_all_should_not_stop_at_the_match_limit() {
        let text = "x".repeat(MATCH_LIMIT + 1);
        let compiled = literal("x").compiled().unwrap().unwrap();
        assert_eq!(
            compiled.find_all(&Rope::from(text.as_str())).len(),
            MATCH_LIMIT
        );
        assert_eq!(
            replace_all(&text, &literal("x"), "y"),
            "y".repeat(MATCH_LIMIT + 1)
        );
    }

    #[test]
    fn empty_regex_matches_should_count() {
        let compiled = regex("^").compiled().unwrap().unwrap();
        assert_eq!(compiled.find_all(&Rope::from("a\nb")), vec![0..0, 2..2]);
        assert_eq!(replace_all("a\nb", &regex("^"), "// "), "// a\n// b");
        assert_eq!(replace_all("baab", &regex("a*"), "-"), "-b-b-");
    }

    #[test]
    fn whole_words_should_only_need_a_boundary_at_word_edges() {
        let word = |text: &str, is_regex| Query {
            whole_word: true,
            regex: is_regex,
            ..literal(text)
        };
        assert_eq!(find("a -foo b", &word("-foo", false)), vec![2..6]);
        assert_eq!(find("x foo( yfoo(z", &word("foo(", false)), vec![2..6]);
        assert_eq!(find("a-foo bfoo", &word("foo", false)), vec![2..5]);
        let compiled = word(r"-\w+", true).compiled().unwrap().unwrap();
        assert_eq!(
            compiled.find_all(&Rope::from("a -foo -foox b-x")),
            vec![2..6, 7..12, 14..16]
        );
        let compiled = word("o+", true).compiled().unwrap().unwrap();
        assert_eq!(compiled.find_all(&Rope::from("foo oo")), vec![4..6]);
        // A regex that matches empty may still match inside a word.
        let compiled = word(r"\B", true).compiled().unwrap().unwrap();
        assert_eq!(compiled.find_all(&Rope::from("ab")), vec![1..1]);
    }

    #[test]
    fn a_whole_word_regex_should_skip_past_a_long_word_it_is_joined_to() {
        let compiled = Query {
            whole_word: true,
            regex: true,
            ..literal("o+")
        }
        .compiled()
        .unwrap()
        .unwrap();
        let text = format!("f{} oo", "o".repeat(200_000));
        let started = std::time::Instant::now();
        let found = compiled.find_all(&Rope::from(text.as_str()));
        // Trying each of the word's chars would take minutes.
        assert_eq!(
            (found, started.elapsed() < std::time::Duration::from_secs(5)),
            (
                vec![Range {
                    start: 200_002,
                    end: 200_004
                }],
                true
            )
        );
    }

    #[test]
    fn a_literal_replacement_should_be_the_template_as_typed() {
        let mut compiled = literal("a").compiled().unwrap().unwrap();
        assert_eq!(
            compiled.replacement(&Rope::from("xa"), &(1..2), r"$1\n"),
            r"$1\n"
        );
        let mut compiled = regex(r"\B(o)").compiled().unwrap().unwrap();
        assert_eq!(
            compiled.replacement(&Rope::from("foo"), &(2..3), "[$1]"),
            "[o]"
        );
    }
}
