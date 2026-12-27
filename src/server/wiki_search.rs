//! The search over the pages of one version of a wiki.
//!
//! # What is searched
//!
//! A search covers the version of the URL, as [`Wiki::version`] resolves it, at one commit, and the
//! pages that [`repo::pages`](crate::server::repo::pages) lists there: their title, their address,
//! their headings, and their text ([`repo::page_text`](crate::server::repo::page_text)). A title is
//! what the page shows as one: its first heading, or the last part of its address. A page that has a
//! conflict, isn't text, is over [`Limits::max_file_text`], or takes its parser too long
//! ([`parse_worker`](crate::server::parse_worker)) is found by its name only, which is the title made
//! of its address and the address itself.
//!
//! # Matching
//!
//! A page matches if it has every word of the query. The words are what spaces separate, without
//! quotes and backticks around them and punctuation at their end. A word matches at the start of a
//! word of the page, so the last one matches while it is typed. A word starts after anything but a
//! letter or digit, and where letters and digits meet: `page` finds `wiki_page`, and `0.4` finds
//! `v0.4.2`. A query word that starts with another character, like `--draft`, matches anywhere, and
//! so does one in a script that writes no spaces between words. [`fold`] says which characters are
//! the same.
//!
//! [`Rank`] orders the pages: a word in the title counts more than one in a heading or the address,
//! which counts more than one in the text. Pages of the same rank are in the order of their files,
//! so the same query on the same commit always gives the same answer.
//!
//! # Reading and keeping the texts
//!
//! There is no index. The first search at a commit reads all of its pages, and [`WikiTexts`] keeps
//! their texts, by project and commit, within [`Limits::wiki_text_cache_bytes`]. Everyone who
//! searches the commit meanwhile waits for that one reading. At another commit of the project, only
//! the files that aren't in one of the last commits are read, by the ID of their content.
//!
//! Limits keep a hostile wiki from using up the server, and [`WikiSearchCoverage`] says what they
//! left out: at most [`MAX_PAGES`](crate::server::repo::pages::MAX_PAGES) pages,
//! [`Limits::wiki_search_bytes`] of files, and [`Limits::wiki_search_time`] to read them. A page
//! that a limit left out is still found by its name. When the time was too short, the next search
//! goes on where this one stopped.
//!
//! [`Limits::max_file_text`]: crate::server::project::Limits::max_file_text
//! [`Limits::wiki_text_cache_bytes`]: crate::server::project::Limits::wiki_text_cache_bytes
//! [`Limits::wiki_search_bytes`]: crate::server::project::Limits::wiki_search_bytes
//! [`Limits::wiki_search_time`]: crate::server::project::Limits::wiki_search_time

use std::cmp::Reverse;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;

use jj_lib::backend::{CommitId, FileId};
use lru::LruCache;
use memchr::memmem::Finder;
use parking_lot::Mutex;
use tokio::sync::{OnceCell, Semaphore};
use treat::extract::Extract;
use treat::search::SnippetPart;

use crate::AppState;
use crate::server::auth::SignedIn;
use crate::server::entities::user;
use crate::server::error::{ApiError, ApiResult};
use crate::server::repo::job;
use crate::server::repo::page_text::{
    Document, FileText, PageText, ReadLimit, Text, TextLimits, fold,
};
use crate::server::repo::pages::{Page, Pages};
use crate::server::storage::ProjectId;
use crate::server::typeid::UserId;
use crate::server::wiki::{ShownVersion, Wiki, project_of};

/// Longest query, in characters. The fields of the web client take no more.
const MAX_QUERY_CHARS: usize = 128;

/// Most words of a query. One within [`MAX_QUERY_CHARS`] can only have more if [`fold`] makes words
/// of a single character.
const MAX_QUERY_WORDS: usize = MAX_QUERY_CHARS / 2;

/// Most matches that an answer has.
const MAX_MATCHES: usize = 30;

/// Characters of a snippet of the text, and of a title or a heading.
const SNIPPET_CHARS: usize = 180;
const TITLE_CHARS: usize = 120;

/// Longest anchor in an answer, in bytes. A heading can be as long as its file, and many pages can be
/// that file; a match below one leads to the start of its page.
const MAX_ANCHOR: usize = 1024;

/// Characters that a snippet shows before its first match.
const LEAD_CHARS: usize = 40;

/// Places of each word that are looked at for the best snippet of a section.
const SNIPPET_HITS: usize = 64;

/// Wikis that are read at once. Until it is kept, the text of a wiki isn't counted.
const READINGS: usize = 4;

/// Commits whose texts are kept, and those of a project that a new one takes files from.
const KEPT_COMMITS: usize = 1024;
const REUSED_COMMITS: usize = 4;

/// The pages of one commit with their texts.
pub struct Corpus {
    /// In the order of their files.
    pages: Vec<Entry>,
    /// The wiki has more pages than are listed.
    more: bool,
    limit: Option<ReadLimit>,
    memory: usize,
}

struct Entry {
    /// Its address.
    path: String,
    path_folded: String,
    /// The title made of the address, as it shows and folded.
    name: String,
    name_folded: String,
    text: PageText,
}

impl Entry {
    fn new(page: Page, text: PageText) -> Self {
        let name = page_name(&page.path);
        Self {
            path_folded: fold(&page.path),
            name_folded: fold(&name),
            path: page.path,
            name,
            text,
        }
    }

    fn document(&self) -> Option<&Document> {
        match &self.text {
            PageText::Read(_, file) => file.document.as_deref(),
            PageText::Unreadable | PageText::Unread => None,
        }
    }

    fn title(&self) -> Text<'_> {
        let document = self.document();
        match document.and_then(|document| Some(document.heading(document.title()?))) {
            Some(title) => title,
            None => Text {
                shown: &self.name,
                folded: &self.name_folded,
            },
        }
    }

    fn memory(&self) -> usize {
        size_of::<Self>()
            + self.path.len()
            + self.path_folded.len()
            + self.name.len()
            + self.name_folded.len()
            + self.document().map_or(0, Document::memory)
    }
}

/// The title of a page without a heading at its start: `pageTitle` in `project-wiki.tsx`.
fn page_name(path: &str) -> String {
    let last = path.rsplit('/').next().unwrap_or_default();
    if last.is_empty() {
        return "Home".to_owned();
    }
    let words: Vec<_> = last
        .split(['-', '_'])
        .filter(|word| !word.is_empty())
        .collect();
    let words = words.join(" ");
    let name = match words.trim() {
        "" => last,
        words => words,
    };
    let mut chars = name.chars();
    let first = chars.next().into_iter().flat_map(char::to_uppercase);
    first.chain(chars).collect()
}

impl Corpus {
    fn new(pages: Pages, texts: Vec<PageText>, limit: Option<ReadLimit>) -> Self {
        let entries = pages.pages.into_iter().zip(texts);
        let entries: Vec<_> = entries.map(|(page, text)| Entry::new(page, text)).collect();
        Self {
            memory: size_of::<Self>() + entries.iter().map(Entry::memory).sum::<usize>(),
            pages: entries,
            more: pages.truncated,
            limit,
        }
    }

    /// The memory that it takes. A document that other commits have too counts for each of them.
    pub fn memory(&self) -> usize {
        self.memory
    }

    /// The files that were read.
    pub fn files(&self) -> impl Iterator<Item = (FileId, FileText)> {
        self.pages.iter().filter_map(|page| match &page.text {
            PageText::Read(id, file) => Some((id.clone(), file.clone())),
            PageText::Unreadable | PageText::Unread => None,
        })
    }

    fn coverage(&self) -> WikiSearchCoverage {
        let mut coverage = WikiSearchCoverage {
            pages: 0,
            unreadable: 0,
            unread: 0,
            more: self.more,
            limit: self.limit,
        };
        for page in &self.pages {
            *match &page.text {
                PageText::Read(_, file) if file.document.is_some() => &mut coverage.pages,
                PageText::Read(..) | PageText::Unreadable => &mut coverage.unreadable,
                PageText::Unread => &mut coverage.unread,
            } += 1;
        }
        coverage
    }
}

/// The texts of the wikis that were searched last, for all projects (see the module documentation).
pub struct WikiTexts {
    kept: Mutex<Kept>,
    budget: usize,
    readings: Semaphore,
}

type Key = (ProjectId, CommitId);

/// The texts of a commit, once they are read.
type Cell = Arc<OnceCell<Arc<Corpus>>>;

struct Kept {
    commits: LruCache<Key, Slot>,
    memory: usize,
}

struct Slot {
    cell: Cell,
    /// What it counts for in [`Kept::memory`]; nothing until it is read.
    memory: usize,
}

impl WikiTexts {
    pub fn new(budget: usize) -> Self {
        let commits = NonZeroUsize::new(KEPT_COMMITS).expect("some commits are kept");
        Self {
            kept: Mutex::new(Kept {
                commits: LruCache::new(commits),
                memory: 0,
            }),
            budget,
            readings: Semaphore::new(READINGS),
        }
    }

    /// The memory of all texts that are kept.
    pub fn memory(&self) -> usize {
        self.kept.lock().memory
    }

    /// The place of the texts of `key`, and the documents of the project that are there already.
    /// The place is a new one if the time was too short to read all of the pages.
    pub(crate) fn cell(&self, key: &Key) -> (Cell, Vec<Arc<Corpus>>) {
        let mut kept = self.kept.lock();
        let Kept { commits, memory } = &mut *kept;
        if let Some(slot) = commits.get(key)
            && slot
                .cell
                .get()
                .is_none_or(|read| read.limit != Some(ReadLimit::Time))
        {
            return (slot.cell.clone(), Vec::new());
        }
        let read = commits.iter().filter(|((project, _), _)| *project == key.0);
        let known = read.filter_map(|(_, slot)| slot.cell.get().cloned());
        let known = known.take(REUSED_COMMITS).collect();
        let slot = Slot {
            cell: Cell::default(),
            memory: 0,
        };
        let cell = slot.cell.clone();
        if let Some((_, old)) = commits.push(key.clone(), slot) {
            *memory -= old.memory;
        }
        (cell, known)
    }

    /// Counts `corpus`, which was read into `cell`, and drops the texts that were not used for the
    /// longest time until all of them fit.
    fn count(&self, key: &Key, cell: &Cell, corpus: &Corpus) {
        let mut kept = self.kept.lock();
        let Kept { commits, memory } = &mut *kept;
        let Some(slot) = commits
            .peek_mut(key)
            .filter(|slot| Arc::ptr_eq(&slot.cell, cell))
        else {
            return;
        };
        slot.memory = corpus.memory;
        *memory += corpus.memory;
        while *memory > self.budget
            && let Some((_, old)) = commits.pop_lru()
        {
            *memory -= old.memory;
        }
    }
}

/// The texts of `commit`, read once for all who ask for them at the same time.
pub async fn corpus(
    state: &AppState,
    wiki: &Wiki,
    commit: &CommitId,
    caller: Option<&UserId>,
) -> ApiResult<Arc<Corpus>> {
    let project = wiki.snapshot.project();
    let texts = &project.caches().wiki_texts;
    let key = (project.id, commit.clone());
    let (cell, known) = texts.cell(&key);
    // A caller who goes away leaves the reading to the next one that waits.
    let read = cell.get_or_try_init(|| async {
        let _reading = texts.readings.acquire().await.map_err(ApiError::internal)?;
        let known: HashMap<_, _> = known.iter().flat_map(|corpus| corpus.files()).collect();
        let pages = wiki.pages(state, commit).await?;
        let limits = project.limits();
        let limits = TextLimits {
            file: limits.max_file_text,
            total: limits.wiki_search_bytes,
            time: limits.wiki_search_time,
        };
        let (read, limit) = wiki
            .snapshot
            .page_texts(commit, &pages.pages, known, limits, caller)
            .await?;
        let corpus = Arc::new(Corpus::new(pages, read, limit));
        texts.count(&key, &cell, &corpus);
        Ok::<_, ApiError>(corpus)
    });
    Ok(read.await?.clone())
}

/// The words of a query. Each has a bit in a [`Words`]; the bit after them is for all of them in a
/// row.
struct Query {
    words: Vec<Word>,
}

/// A set of the words of a query, which has at most [`MAX_QUERY_WORDS`].
type Words = u128;

struct Word {
    finder: Finder<'static>,
    len: usize,
    /// It matches at the start of a word only.
    starts: bool,
}

impl Word {
    fn new(text: &str) -> Self {
        let first = text.chars().next();
        Self {
            finder: Finder::new(text.as_bytes()).into_owned(),
            len: text.len(),
            starts: first.is_some_and(|first| first.is_alphanumeric() && !unspaced(first)),
        }
    }

    fn hits<'a>(&'a self, text: &'a str) -> Hits<'a> {
        Hits {
            word: self,
            text,
            from: 0,
        }
    }
}

/// The places where a word matches in a folded text. They don't overlap.
struct Hits<'a> {
    word: &'a Word,
    text: &'a str,
    from: usize,
}

impl Iterator for Hits<'_> {
    type Item = Range<usize>;

    fn next(&mut self) -> Option<Range<usize>> {
        loop {
            let rest = self.text.get(self.from..)?;
            let at = self.from + self.word.finder.find(rest.as_bytes())?;
            let first = self.text[at..].chars().next()?;
            let mut before = self.text[..at].chars().next_back();
            if !self.word.starts || before.is_none_or(|before| is_start(before, first)) {
                self.from = at + self.word.len;
                return Some(at..self.from);
            }
            // On to the next start of a word, or a run like `aaaa` would be compared at each letter.
            let next = self.text[at..].char_indices().find(|(_, char)| {
                let start = before.is_some_and(|before| is_start(before, *char));
                before = Some(*char);
                start
            });
            self.from = at + next?.0;
        }
    }
}

/// Whether a word starts between the characters `before` and `after`.
fn is_start(before: char, after: char) -> bool {
    !before.is_alphanumeric()
        || !after.is_alphanumeric()
        || before.is_numeric() != after.is_numeric()
        || unspaced(before)
        || unspaced(after)
}

/// Whether `char` is of a script that writes no spaces between words: Thai, Lao, Myanmar, Khmer,
/// kana, and Chinese characters.
fn unspaced(char: char) -> bool {
    matches!(
        char,
        '\u{e00}'..='\u{eff}'
            | '\u{1000}'..='\u{109f}'
            | '\u{1780}'..='\u{17ff}'
            | '\u{3040}'..='\u{30ff}'
            | '\u{3400}'..='\u{4dbf}'
            | '\u{4e00}'..='\u{9fff}'
            | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{3ffff}'
    )
}

/// How well a page matches, the most important part first.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Rank {
    /// For each word, 3 if the title has it, 2 for a heading or the address, and 1 for the text.
    places: u32,
    /// The words are somewhere in a row, as in the query.
    row: bool,
    /// The words that match a whole word at their best place, not only its start.
    whole: u32,
    /// Most words that one section or the title has.
    together: u32,
    /// All places where a word matches.
    hits: u32,
}

/// A page that matches.
struct Match<'a> {
    page: &'a Entry,
    /// The section with the most words, if a section has any.
    section: Option<usize>,
    rank: Rank,
}

impl Query {
    /// `None` for a query without words.
    fn parse(text: &str) -> ApiResult<Option<Self>> {
        if text.chars().nth(MAX_QUERY_CHARS).is_some() {
            return Err(ApiError::bad_request(
                "bad_query",
                format!("a search has at most {MAX_QUERY_CHARS} characters"),
            ));
        }
        let folded = fold(text);
        let quotes = ['`', '"', '\''];
        let mut words = Vec::new();
        for word in folded.split_whitespace() {
            let bare = word
                .trim_matches(quotes)
                .trim_end_matches([',', ';', '.', ':', '?', '!']);
            let bare = match bare.trim_matches(quotes) {
                "" => word,
                bare => bare,
            };
            if !words.contains(&bare) {
                words.push(bare);
            }
        }
        if words.is_empty() {
            return Ok(None);
        }
        if words.len() > MAX_QUERY_WORDS {
            return Err(ApiError::bad_request(
                "bad_query",
                format!("a search has at most {MAX_QUERY_WORDS} words"),
            ));
        }
        let row = (words.len() > 1).then(|| words.join(" "));
        let words = words
            .into_iter()
            .chain(row.as_deref())
            .map(Word::new)
            .collect();
        Ok(Some(Self { words }))
    }

    /// The words, without all of them in a row.
    fn single(&self) -> &[Word] {
        match self.words.len() {
            1 => &self.words,
            len => &self.words[..len - 1],
        }
    }

    /// How `page` matches. `sections` is memory for the words of each section and its heading.
    fn find<'a>(&self, page: &'a Entry, sections: &mut Vec<(Words, Words)>) -> Option<Match<'a>> {
        let title = page.title().folded;
        let document = page.document();
        let text = document.map_or("", Document::folded);
        let has = |word: &Word| {
            [title, &page.path_folded, text]
                .iter()
                .any(|text| word.hits(text).next().is_some())
        };
        if !self.single().iter().all(has) {
            return None;
        }
        sections.clear();
        sections.resize(document.map_or(0, Document::sections), (0, 0));
        let single = self.single().len();
        let singles: Words = (1 << single) - 1;
        let mut rank = Rank::default();
        let mut in_title: Words = 0;
        for (index, word) in self.words.iter().enumerate() {
            let bit: Words = 1 << index;
            let mut best = (0, false);
            let mut hit = |place, text: &str, hit: Range<usize>| {
                let end = text[..hit.end]
                    .chars()
                    .next_back()
                    .zip(text[hit.end..].chars().next());
                let whole = end.is_none_or(|(last, next)| is_start(last, next));
                best = best.max((place, whole));
                rank.hits = rank.hits.saturating_add(u32::from(index < single));
            };
            for found in word.hits(title) {
                in_title |= bit;
                hit(3, title, found);
            }
            for found in word.hits(&page.path_folded) {
                hit(2, &page.path_folded, found);
            }
            if let Some(document) = document {
                let mut section = 0;
                for found in word.hits(text) {
                    while document
                        .starts(section + 1)
                        .is_some_and(|(start, _)| start <= found.start)
                    {
                        section += 1;
                    }
                    let below = document
                        .starts(section)
                        .is_some_and(|(_, below)| found.start >= below);
                    sections[section].0 |= bit;
                    if !below {
                        sections[section].1 |= bit;
                    }
                    hit(if below { 1 } else { 2 }, text, found);
                }
            }
            if index < single {
                rank.places += best.0;
                rank.whole += u32::from(best.1);
            } else {
                rank.row = best.0 > 0;
            }
        }
        let score = |(all, heading): &(Words, Words)| {
            (
                (all & singles).count_ones(),
                all & !singles,
                (heading & singles).count_ones(),
            )
        };
        // The first one of the best.
        let section = sections
            .iter()
            .enumerate()
            .max_by_key(|(index, words)| (score(words), Reverse(*index)));
        let section = section.filter(|(_, (all, _))| all & singles != 0);
        let together = section.map_or(0, |(_, words)| score(words).0);
        rank.together = together.max((in_title & singles).count_ones());
        Some(Match {
            page,
            section: section.map(|(index, _)| index),
            rank,
        })
    }

    /// Where words match in `text`: the first places of each word, merged and sorted, with the words
    /// of each.
    fn places(&self, text: &str) -> Vec<(Range<usize>, Words)> {
        let mut places = Vec::new();
        for (index, word) in self.single().iter().enumerate() {
            let hits = word.hits(text).take(SNIPPET_HITS);
            places.extend(hits.map(|hit| (hit, 1 << index)));
        }
        places.sort_unstable_by_key(|(hit, _)| (hit.start, hit.end));
        places.dedup_by(|(next, words), (hit, merged)| {
            let overlap = next.start < hit.end;
            if overlap {
                hit.end = hit.end.max(next.end);
                *merged |= *words;
            }
            overlap
        });
        places
    }

    /// At most `max` characters of `text` around the place with the most words, as plain text in
    /// parts, of which the matches are marked.
    fn excerpt(&self, text: Text<'_>, max: usize) -> Vec<SnippetPart> {
        let places = self.places(text.folded);
        let best = best_place(&places, max);
        // More than the excerpt can hold.
        let near = places[best..].iter().map(|(hit, _)| hit.clone());
        let end = near.clone().next().map_or(0, |hit| hit.end + max * 4);
        let near: Vec<_> = near.take_while(|hit| hit.start < end).collect();
        let marks = text.shown_ranges(&near);
        let text = text.shown;
        let first = marks.first().cloned().unwrap_or(0..0);
        let after = |from: usize, chars: usize| {
            text[from..]
                .char_indices()
                .nth(chars)
                .map_or(text.len(), |(offset, _)| from + offset)
        };
        let mut start = 0;
        if first.end > after(0, max) {
            let lead = text[..first.start]
                .char_indices()
                .rev()
                .take(LEAD_CHARS)
                .last();
            start = lead.map_or(first.start, |(offset, _)| offset);
            let space = text[start..first.start].find(' ');
            start = space.map_or(start, |space| start + space + 1);
        }
        let mut end = after(start, max);
        if end < text.len() {
            let space = text[start..end].rfind(' ').map(|space| start + space);
            end = space
                .filter(|space| *space >= first.end.max(start + 1))
                .unwrap_or(end);
        }
        let mut parts = Vec::new();
        let mut part = |text: &str, matched| {
            if !text.is_empty() {
                let text = text.to_owned();
                parts.push(SnippetPart { text, matched });
            }
        };
        let mut at = start;
        if start > 0 {
            part("…", false);
        }
        for mark in marks {
            let mark = mark.start.max(at)..mark.end.min(end);
            if mark.start < mark.end {
                part(&text[at..mark.start], false);
                part(&text[mark.clone()], true);
                at = mark.end;
            }
        }
        part(&text[at..end], false);
        if end < text.len() {
            part("…", false);
        }
        parts
    }

    fn answer(&self, found: &Match<'_>) -> WikiMatch {
        let page = found.page;
        let mut heading = None;
        let mut text = Vec::new();
        if let Some(document) = page.document() {
            let section = found.section.unwrap_or(0);
            // The title is shown already, and its section is the start of the page.
            if section > 0 && Some(section) != document.title() {
                heading = Some(WikiMatchHeading {
                    text: self.excerpt(document.heading(section), TITLE_CHARS),
                    anchor: Some(document.anchor(section))
                        .filter(|anchor| anchor.len() <= MAX_ANCHOR)
                        .unwrap_or_default()
                        .to_owned(),
                });
            }
            text = self.excerpt(document.text(section), SNIPPET_CHARS);
        }
        WikiMatch {
            path: page.path.clone(),
            title: self.excerpt(page.title(), TITLE_CHARS),
            heading,
            text,
        }
    }
}

/// The index of the first of `places` from which about `max` characters have the most words, and
/// have them the closest together.
fn best_place(places: &[(Range<usize>, Words)], max: usize) -> usize {
    let mut best = (0, Reverse(0));
    let mut index = 0;
    for (from, (start, _)) in places.iter().enumerate() {
        let mut words: Words = 0;
        let mut span = 0;
        let near = places[from..]
            .iter()
            .take_while(|(hit, _)| hit.end <= start.start + max);
        for (hit, more) in near {
            if more & !words != 0 {
                words |= more;
                span = hit.end - start.start;
            }
        }
        let score = (words.count_ones(), Reverse(span));
        if score > best {
            best = score;
            index = from;
        }
    }
    index
}

/// The answer of a search.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiSearch {
    /// The version that was searched. Without a commit, nothing was.
    pub version: ShownVersion,
    /// The best matches first.
    pub matches: Vec<WikiMatch>,
    /// How many pages match, also those that `matches` leaves out.
    pub total: i32,
    pub coverage: WikiSearchCoverage,
}

/// A page that has all words of the query. Its texts are plain text, not markup.
#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiMatch {
    /// The address of the page.
    pub path: String,
    pub title: Vec<SnippetPart>,
    /// The heading above `text`; `None` at the start of the page, and below its title.
    pub heading: Option<WikiMatchHeading>,
    /// A piece of the section that has the most words of the query. Empty if the page was searched
    /// by its name only, or has no text there.
    pub text: Vec<SnippetPart>,
}

#[treat::schema]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WikiMatchHeading {
    pub text: Vec<SnippetPart>,
    /// The ID of the heading, without the prefix that the page puts before it; empty if it is too
    /// long.
    pub anchor: String,
}

/// What a search covered.
#[treat::schema]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WikiSearchCoverage {
    /// Pages whose text was searched.
    pub pages: i32,
    /// Pages that were searched by name only, because they have a conflict, aren't text, are too
    /// large, or take too long to parse.
    pub unreadable: i32,
    /// Pages that were searched by name only, because `limit` came before them.
    pub unread: i32,
    /// The wiki has more pages, which were not searched at all.
    pub more: bool,
    pub limit: Option<ReadLimit>,
}

/// The pages of `version` of the wiki of the project at `path` that have all words of `text`, at
/// most `limit` of them.
#[treat::rpc(browser)]
pub async fn search_wiki(
    state: &AppState,
    signed_in: Extract<SignedIn>,
    path: String,
    version: String,
    text: String,
    limit: i32,
) -> ApiResult<WikiSearch> {
    let limit = usize::try_from(limit).unwrap_or(0);
    search(state, signed_in.user(), &path, &version, &text, limit).await
}

/// [`search_wiki`] for `viewer`.
pub async fn search(
    state: &AppState,
    viewer: &user::Model,
    path: &str,
    version: &str,
    text: &str,
    limit: usize,
) -> ApiResult<WikiSearch> {
    let project = project_of(state, viewer, path).await?;
    let wiki = Wiki::open(state, &project).await?.ok_or_else(|| {
        ApiError::not_found("wiki_not_found", format!("{} has no wiki", project.path))
    })?;
    let query = Query::parse(text)?;
    let version = wiki.version(state, version).await?;
    let commit = version.commit.as_ref();
    let commit = commit.and_then(|commit| CommitId::try_from_hex(&commit.commit_id));
    let mut answer = WikiSearch {
        version,
        matches: Vec::new(),
        total: 0,
        coverage: WikiSearchCoverage::default(),
    };
    let Some(commit) = commit else {
        return Ok(answer);
    };
    let corpus = corpus(state, &wiki, &commit, Some(&viewer.id)).await?;
    answer.coverage = corpus.coverage();
    if let Some(query) = query {
        let project = wiki.snapshot.project();
        let timeout = project.limits().revset_timeout;
        let limit = limit.min(MAX_MATCHES);
        let found = job::run(project, Some(timeout), move || {
            matches(&corpus, &query, limit)
        });
        (answer.matches, answer.total) = found.await?;
    }
    Ok(answer)
}

/// The best `limit` matches of `query`, and the number of all of them.
fn matches(corpus: &Corpus, query: &Query, limit: usize) -> ApiResult<(Vec<WikiMatch>, i32)> {
    let mut found = Vec::new();
    let mut sections = Vec::new();
    for page in &corpus.pages {
        job::check()?;
        found.extend(query.find(page, &mut sections));
    }
    // Stable, so pages of the same rank stay in the order of their files.
    found.sort_by_key(|found| Reverse(found.rank));
    let total = i32::try_from(found.len()).unwrap_or(i32::MAX);
    found.truncate(limit);
    let mut matches = Vec::with_capacity(found.len());
    for found in &found {
        job::check()?;
        matches.push(query.answer(found));
    }
    Ok((matches, total))
}
