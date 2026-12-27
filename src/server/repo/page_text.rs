//! The text of the pages of a wiki as a reader sees it, for the search ([`wiki_search`]).
//!
//! [`Document`] is the text of one Markdown file, in sections: one for each heading, with the
//! anchor that the page gives it, and one for what comes before the first heading. It follows
//! `src/components/markdown.tsx`, which shows the page: markup, URLs, comments and link definitions
//! are left out, and other HTML is text, because the page shows it as text. The text is kept twice,
//! as it shows and folded for the comparison ([`fold`]).
//!
//! [`Snapshot::page_texts`] reads the pages of one commit within [`TextLimits`]. Nothing of a file
//! over the limit is decoded.
//!
//! [`wiki_search`]: crate::server::wiki_search

use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use jj_lib::backend::{CommitId, FileId, TreeValue};
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use pulldown_cmark::{CowStr, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::char::decompose_compatible;

use crate::server::error::{ApiError, ApiResult};
use crate::server::parse_worker::{Failure, Worker};
use crate::server::repo::backend::ShelterBackend;
use crate::server::repo::files;
use crate::server::repo::jj_repo::backend_err;
use crate::server::repo::pages::Page;
use crate::server::repo::snapshot::Snapshot;
use crate::server::typeid::UserId;

/// The text of a Markdown file.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Document {
    shown: Box<str>,
    folded: Box<str>,
    /// Never empty: the first one has no heading.
    sections: Box<[Section]>,
    titled: bool,
}

/// Where a section starts in the texts of its document. It ends where the next one starts.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Section {
    shown: Start,
    folded: Start,
    anchor: Box<str>,
}

/// The offset of the heading, and the one of the text below it. A line break ends each.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Start {
    heading: u32,
    text: u32,
}

/// A piece of text as it shows and folded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Text<'a> {
    pub shown: &'a str,
    pub folded: &'a str,
}

impl Document {
    /// The text of the Markdown `source`; `None` if it would take more than `max` bytes of memory.
    ///
    /// The parser takes quadratic time on some texts and can't be stopped, so the server calls this
    /// through [`Worker::page`].
    pub fn parse(source: &str, max: usize) -> Option<Self> {
        let options =
            Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
        // The page shows `[label][name]` as a link also when nothing defines the name.
        let undefined =
            |_: pulldown_cmark::BrokenLink<'_>| Some((CowStr::Borrowed(""), CowStr::Borrowed("")));
        let parser = Parser::new_with_broken_link_callback(source, options, Some(undefined));
        let mut builder = Builder::default();
        // The end of the comments at the start, until something else shows whether that is a title.
        let mut lead = Some(0);
        let mut titled = false;
        let mut depth = 0usize;
        for (event, range) in parser.into_offset_iter() {
            if builder.size() > max {
                return None;
            }
            if depth == 0
                && let Some(end) = lead
            {
                // Link definitions are no events, but the page looks at them too.
                let defined = !source[end..range.start.max(end)].trim().is_empty();
                let comment = matches!(event, Event::Start(Tag::HtmlBlock))
                    && is_comment(&source[range.clone()]);
                titled = !defined
                    && matches!(
                        &event,
                        Event::Start(Tag::Heading {
                            level: HeadingLevel::H1,
                            ..
                        })
                    );
                lead = (comment && !defined).then_some(range.end);
            }
            match &event {
                Event::Start(_) => depth += 1,
                Event::End(_) => depth = depth.saturating_sub(1),
                _ => {}
            }
            builder.event(event, &source[range]);
        }
        builder.finish(titled, max)
    }

    pub fn sections(&self) -> usize {
        self.sections.len()
    }

    /// The text of all sections, folded. A line break separates the headings and the texts.
    pub fn folded(&self) -> &str {
        &self.folded
    }

    /// Where the section `index` starts in [`Self::folded`], and where the text under its heading
    /// does.
    pub fn starts(&self, index: usize) -> Option<(usize, usize)> {
        let start = self.sections.get(index)?.folded;
        Some((start.heading as usize, start.text as usize))
    }

    /// The heading of the section `index`; empty for the start of the file.
    pub fn heading(&self, index: usize) -> Text<'_> {
        let section = &self.sections[index];
        let line = |start: Start| start.heading as usize..start.text as usize - 1;
        Text {
            shown: &self.shown[line(section.shown)],
            folded: &self.folded[line(section.folded)],
        }
    }

    /// The text of the section `index`, without its heading.
    pub fn text(&self, index: usize) -> Text<'_> {
        let section = &self.sections[index];
        let next = self.sections.get(index + 1);
        let (shown_end, folded_end) = next.map_or((self.shown.len(), self.folded.len()), |next| {
            (next.shown.heading as usize, next.folded.heading as usize)
        });
        Text {
            shown: &self.shown[section.shown.text as usize..shown_end - 1],
            folded: &self.folded[section.folded.text as usize..folded_end - 1],
        }
    }

    /// The ID of the heading of the section `index` on the page, without the prefix that the page
    /// puts before it.
    pub fn anchor(&self, index: usize) -> &str {
        &self.sections[index].anchor
    }

    /// The section whose heading is the title of the page: a file that starts with a heading of
    /// the first level has its title there.
    pub fn title(&self) -> Option<usize> {
        self.titled.then_some(1)
    }

    /// The memory that the document takes.
    pub fn memory(&self) -> usize {
        let anchors: usize = self
            .sections
            .iter()
            .map(|section| section.anchor.len())
            .sum();
        size_of::<Self>()
            + size_of_val(&*self.sections)
            + anchors
            + self.shown.len()
            + self.folded.len()
    }
}

#[derive(Default)]
struct Builder {
    shown: String,
    sections: Vec<(Start, Box<str>)>,
    /// Where the text or the heading that is being written starts.
    field: usize,
    /// The heading that is being written: its source without the markup around it.
    heading: Option<String>,
    /// How many headings had each anchor so far.
    anchors: HashMap<String, usize>,
    /// Whitespace comes before the next character.
    space: bool,
}

impl Builder {
    fn size(&self) -> usize {
        self.shown.len() + self.sections.len() * size_of::<Section>()
    }

    fn event(&mut self, event: Event<'_>, source: &str) {
        if self.sections.is_empty() {
            self.start_section();
            self.start_text("");
        }
        match event {
            Event::Start(Tag::Heading { .. }) => {
                self.shown.push('\n');
                self.start_section();
                self.heading = Some(String::new());
            }
            Event::End(TagEnd::Heading(_)) => {
                let heading = self.heading.take().unwrap_or_default();
                let anchor = self.anchor(&heading);
                self.start_text(&anchor);
            }
            Event::Start(Tag::HtmlBlock) => {
                self.space = true;
                if !is_comment(source) && !source.trim_start().starts_with("<?") {
                    self.push(source);
                }
            }
            Event::Text(text) => {
                // The page leaves entities that it doesn't know as they are.
                let entity = source.starts_with('&') && *text != *source;
                let text = if entity && !shows_entity(source) {
                    source
                } else {
                    &text
                };
                self.push(text);
                self.push_heading(text);
            }
            Event::Code(code) => {
                self.push(&code);
                self.push_heading(source);
            }
            Event::InlineHtml(html) => {
                if !html.starts_with("<!--") {
                    self.push(&html);
                }
                self.push_heading(source);
            }
            Event::SoftBreak | Event::HardBreak => {
                self.space = true;
                self.push_heading(source);
            }
            Event::Start(
                Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Link { .. }
                | Tag::Image { .. },
            )
            | Event::End(
                TagEnd::Emphasis
                | TagEnd::Strong
                | TagEnd::Strikethrough
                | TagEnd::Link
                | TagEnd::Image,
            ) => {}
            _ => self.space = true,
        }
    }

    /// Adds `text`, with one space for all whitespace between two words.
    fn push(&mut self, text: &str) {
        for word in text.split_inclusive(char::is_whitespace) {
            let trimmed = word.trim_end();
            if !trimmed.is_empty() {
                if self.space && self.shown.len() > self.field {
                    self.shown.push(' ');
                }
                self.shown.push_str(trimmed);
                self.space = false;
            }
            self.space |= trimmed.len() < word.len();
        }
    }

    fn push_heading(&mut self, source: &str) {
        if let Some(heading) = &mut self.heading {
            heading.push_str(source);
        }
    }

    fn start_field(&mut self) {
        self.field = self.shown.len();
        self.space = false;
    }

    fn start_section(&mut self) {
        self.start_field();
        let at = self.offset();
        self.sections.push((
            Start {
                heading: at,
                text: at,
            },
            "".into(),
        ));
    }

    fn start_text(&mut self, anchor: &str) {
        self.shown.push('\n');
        self.start_field();
        let at = self.offset();
        if let Some((start, id)) = self.sections.last_mut() {
            start.text = at;
            *id = anchor.into();
        }
    }

    fn offset(&self) -> u32 {
        u32::try_from(self.shown.len()).expect("a document is smaller than its limit")
    }

    /// The anchor of a heading with the text `heading`, as `headingId` in `markdown.tsx` makes it.
    fn anchor(&mut self, heading: &str) -> String {
        static DROPPED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"[^\p{L}\p{M}\p{N}\p{Pc}\- ]").expect("the pattern is valid")
        });
        let slug = heading.trim().to_lowercase();
        let slug = DROPPED.replace_all(&slug, "").replace(' ', "-");
        let used = self.anchors.entry(slug.clone()).or_default();
        *used += 1;
        match *used {
            1 => slug,
            used => format!("{slug}-{}", used - 1),
        }
    }

    fn finish(mut self, titled: bool, max: usize) -> Option<Document> {
        if self.sections.is_empty() {
            self.start_section();
            self.start_text("");
        }
        self.shown.push('\n');
        let mut folded = String::with_capacity(self.shown.len());
        let mut sections = Vec::with_capacity(self.sections.len());
        let mut starts = self.sections.into_iter().peekable();
        while let Some((shown, anchor)) = starts.next() {
            let end = starts
                .peek()
                .map_or(self.shown.len(), |(next, _)| next.heading as usize);
            let heading = folded.len() as u32;
            fold_into(
                &self.shown[shown.heading as usize..shown.text as usize],
                &mut folded,
            );
            let text = folded.len() as u32;
            fold_into(&self.shown[shown.text as usize..end], &mut folded);
            sections.push(Section {
                shown,
                folded: Start { heading, text },
                anchor,
            });
            if self.shown.len() + folded.len() + sections.len() * size_of::<Section>() > max {
                return None;
            }
        }
        Some(Document {
            shown: self.shown.into(),
            folded: folded.into(),
            sections: sections.into(),
            titled,
        })
    }
}

fn is_comment(html: &str) -> bool {
    html.trim_start().starts_with("<!--")
}

/// Whether the page decodes `entity`: `decodeEntity` in `markdown.tsx`.
fn shows_entity(entity: &str) -> bool {
    const NAMED: [&str; 12] = [
        "&amp;", "&lt;", "&gt;", "&quot;", "&apos;", "&nbsp;", "&copy;", "&reg;", "&trade;",
        "&hellip;", "&mdash;", "&ndash;",
    ];
    entity.starts_with("&#") || NAMED.contains(&entity)
}

/// `text` for a comparison that doesn't tell apart upper and lower case, letters with and without
/// accents, the forms in which Unicode has one character, and straight and curly quotes.
pub fn fold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    fold_into(text, &mut folded);
    folded
}

fn fold_into(text: &str, folded: &mut String) {
    for char in text.chars() {
        fold_char(char, |char| folded.push(char));
    }
}

fn fold_char(char: char, mut push: impl FnMut(char)) {
    if char.is_ascii() {
        return push(char.to_ascii_lowercase());
    }
    decompose_compatible(char, |char| {
        for char in char.to_lowercase() {
            match char {
                // The accents of Latin, Greek and Cyrillic letters.
                '\u{300}'..='\u{36f}' => {}
                'ß' => ['s', 's'].into_iter().for_each(&mut push),
                'ς' => push('σ'),
                '‘' | '’' => push('\''),
                '“' | '”' => push('"'),
                char => push(char),
            }
        }
    });
}

impl Text<'_> {
    /// Where the ranges `folded` of the folded text are in the text as it shows. They are sorted
    /// and don't overlap. A character belongs to a range that has a part of it.
    pub fn shown_ranges(&self, folded: &[Range<usize>]) -> Vec<Range<usize>> {
        // Each ASCII character is folded to one.
        if self.shown.len() == self.folded.len() && self.shown.is_ascii() {
            return folded.to_vec();
        }
        let mut ranges = Vec::with_capacity(folded.len());
        let mut wanted = folded.iter().peekable();
        let mut start: Option<usize> = None;
        let mut at = 0;
        for (offset, char) in self.shown.char_indices() {
            let mut len = 0;
            fold_char(char, |char| len += char.len_utf8());
            // An accent of its own has no width, and belongs to the letter before it.
            if len == 0 {
                continue;
            }
            while wanted.next_if(|range| range.end <= at).is_some() {
                ranges.extend(start.take().map(|start| start..offset));
            }
            let Some(range) = wanted.peek() else {
                return ranges;
            };
            if start.is_none() && range.start < at + len {
                start = Some(offset);
            }
            at += len;
        }
        ranges.extend(start.map(|start| start..self.shown.len()));
        ranges
    }
}

/// How much [`Snapshot::page_texts`] reads.
#[derive(Clone, Copy, Debug)]
pub struct TextLimits {
    /// The largest file, in bytes.
    pub file: usize,
    /// All files together, in bytes.
    pub total: u64,
    /// Reading stops after the file that is being read at this time.
    pub time: Duration,
}

impl TextLimits {
    /// Most memory that the text of files of `size` bytes may take. Ordinary text takes little more
    /// than twice its size. Files of nothing but headings, or of characters that are folded to many
    /// others, would take much more.
    fn memory(size: usize) -> usize {
        size.saturating_mul(4)
    }
}

/// The limit that ended the reading of a wiki.
#[treat::schema(module = "wiki_search", rename_all = "snake_case")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadLimit {
    /// The size of all pages together.
    Size,
    /// The time. The next search reads on from there.
    Time,
}

/// What was read of a file.
#[derive(Clone, Debug)]
pub struct FileText {
    size: u64,
    /// `None` for a file that isn't text, or whose text takes too much memory or time.
    pub document: Option<Arc<Document>>,
}

/// What was read of a page.
#[derive(Clone, Debug)]
pub enum PageText {
    Read(FileId, FileText),
    /// It has a conflict, or is too large to be read.
    Unreadable,
    /// A limit came before it.
    Unread,
}

impl Snapshot {
    /// The texts of `pages` in `commit`, in their order, and the limit that ended the reading. The
    /// pages nearest to the root are read first. A file of `known` isn't read again.
    pub async fn page_texts(
        &self,
        commit: &CommitId,
        pages: &[Page],
        known: HashMap<FileId, FileText>,
        limits: TextLimits,
        caller: Option<&UserId>,
    ) -> ApiResult<(Vec<PageText>, Option<ReadLimit>)> {
        let commit = commit.clone();
        let files: Vec<_> = pages
            .iter()
            .map(|page| (!page.conflicted).then(|| page.file.clone()))
            .collect();
        // The limit of the time comes first, unless one read hangs.
        let timeout = self.project().limits().revset_timeout.max(limits.time * 2);
        let mut worker = Worker::new(self.project().id, caller);
        self.job(timeout, move |repo| async move {
            let deadline = Instant::now() + limits.time;
            let store = repo.store();
            let backend = ShelterBackend::of(store);
            let commit = store.get_commit_async(&commit).await.map_err(backend_err)?;
            let tree = commit.tree();
            let mut order: Vec<_> = (0..files.len()).collect();
            let depth = |file: &str| file.bytes().filter(|byte| *byte == b'/').count();
            order.sort_by_key(|index| files[*index].as_deref().map(depth));
            let mut texts = vec![PageText::Unread; files.len()];
            let mut size = 0;
            let mut memory = 0;
            for (count, index) in order.iter().copied().enumerate() {
                let text = &mut texts[index];
                *text = PageText::Unreadable;
                let Some(file) = &files[index] else {
                    continue;
                };
                let path = RepoPath::from_internal_string(file).map_err(ApiError::internal)?;
                let value = tree.path_value(path).await.map_err(backend_err)?;
                let Some(Some(TreeValue::File { id, .. })) = value.as_resolved() else {
                    continue;
                };
                let known = known.get(id);
                let file_size = match known {
                    Some(known) => known.size,
                    None => backend.file_size(id).await.map_err(backend_err)?,
                };
                if file_size > limits.file as u64 {
                    continue;
                }
                size += file_size;
                if size > limits.total {
                    *text = PageText::Unread;
                    return Ok((texts, Some(ReadLimit::Size)));
                }
                let read = match known {
                    Some(known) => known.clone(),
                    None => {
                        let bytes = backend.read_file_bytes(id).await.map_err(backend_err)?;
                        let max = TextLimits::memory(limits.file);
                        let document = match files::text(&bytes) {
                            Some(source) => match worker.page(source, max).await {
                                Ok(document) => document.map(Arc::new),
                                Err(Failure::Time | Failure::Crashed) => None,
                                Err(Failure::Busy) => {
                                    *text = PageText::Unread;
                                    return Ok((texts, Some(ReadLimit::Time)));
                                }
                                Err(failure) => return Err(failure.into()),
                            },
                            None => None,
                        };
                        FileText {
                            size: file_size,
                            document,
                        }
                    }
                };
                memory += read.document.as_deref().map_or(0, Document::memory);
                if memory > TextLimits::memory(limits.total as usize) {
                    *text = PageText::Unread;
                    return Ok((texts, Some(ReadLimit::Size)));
                }
                *text = PageText::Read(id.clone(), read);
                let new = known.is_none();
                if new && Instant::now() >= deadline && count + 1 < order.len() {
                    return Ok((texts, Some(ReadLimit::Time)));
                }
            }
            Ok((texts, None))
        })
        .await
    }
}
