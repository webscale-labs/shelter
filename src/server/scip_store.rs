//! The files of a code intelligence index: what [`write`] makes of a project's SCIP protobuf
//! (`index.scip`), and the lookups in it.
//!
//! Project code made the protobuf, and it can have a hundred megabytes. So it is read one document
//! at a time and written out as it comes, and a lookup reads one small file, line by line:
//!
//! | File | Content |
//! | --- | --- |
//! | `files` | The path of each document, one per line, and a tab and the number of its [`Columns`] unless they count UTF-16; other files name it by its line number. |
//! | `file-<hash>` | [`FileIndex`] of one document, as JSON; the hash is that of its path. |
//! | `symbols-<n>` | [`SHARDS`] files with a line per occurrence and documentation of a symbol. The symbol decides on the file, without its package version. |
//! | `names` | A line per definition, for the search. |
//!
//! `local` symbols have a meaning in their document only, so they are in its `file-<hash>` alone.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead as _, BufReader, BufWriter, ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail, ensure};
use prost::bytes::Buf as _;
use prost::encoding::decode_varint;
use serde::{Deserialize, Serialize};

const SHARDS: usize = 64;

/// The largest index that is read.
pub(crate) const MAX_INDEX_BYTES: u64 = 256 << 20;
/// The largest message of an index: one document, held in memory.
const MAX_MESSAGE_BYTES: u64 = 32 << 20;
const MAX_FILES: usize = 100_000;
const MAX_PATH_BYTES: usize = 1024;
const MAX_SYMBOL_BYTES: usize = 4096;
const MAX_DOCUMENTATION_BYTES: usize = 4096;
/// The occurrences and symbols that are kept of one document.
const MAX_FILE_OCCURRENCES: usize = 50_000;
const MAX_PACKAGES: usize = 256;
/// The locations a lookup returns.
pub(crate) const MAX_LOCATIONS: usize = 500;

/// A position in a document, from 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Span(pub i32, pub i32, pub i32, pub i32);

/// What the columns of a document count, by the numbers of SCIP's `PositionEncoding`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Columns {
    Utf8,
    #[default]
    Utf16,
    Utf32,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub(crate) struct FileIndex {
    pub columns: Columns,
    pub symbols: Vec<FileSymbol>,
    pub occurrences: Vec<FileOccurrence>,
    pub truncated: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FileSymbol {
    pub symbol: String,
    /// What the indexer calls it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Of `local` symbols only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct FileOccurrence {
    /// The index in [`FileIndex::symbols`].
    pub symbol: u32,
    pub span: Span,
    pub definition: bool,
}

/// What [`write`] stored.
#[derive(Debug, Default)]
pub(crate) struct Written {
    pub files: usize,
    pub definitions: usize,
    pub bytes: u64,
    /// The packages that the index defines symbols of, by manager and name.
    pub packages: BTreeSet<(String, String)>,
}

/// A global symbol: `<scheme> <manager> <package> <version> <descriptors>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Symbol {
    pub manager: String,
    pub package: String,
    pub descriptors: String,
}

pub(crate) fn is_local(symbol: &str) -> bool {
    symbol.starts_with("local ")
}

impl Symbol {
    /// Reads a global symbol of a named package. In the first four parts, two spaces stand for one,
    /// and a `.` for nothing.
    pub fn parse(symbol: &str) -> Option<Self> {
        if is_local(symbol) {
            return None;
        }
        let mut rest = symbol;
        let mut part = || {
            let mut text = String::new();
            loop {
                let (head, tail) = rest.split_once(' ')?;
                text.push_str(head);
                rest = tail;
                match tail.strip_prefix(' ') {
                    Some(tail) => {
                        text.push(' ');
                        rest = tail;
                    }
                    None => return Some(text),
                }
            }
        };
        let (_scheme, manager, package, _version) = (part()?, part()?, part()?, part()?);
        let named = |text: &str| !text.is_empty() && text != ".";
        (named(&manager) && named(&package) && !rest.is_empty()).then(|| Self {
            manager,
            package,
            descriptors: rest.to_owned(),
        })
    }
}

/// A short name of `symbol` for people.
pub(crate) fn display_name(symbol: &str) -> String {
    let parsed = Symbol::parse(symbol);
    let descriptors = parsed.as_ref().map_or(symbol, |s| s.descriptors.as_str());
    let name = descriptors
        .trim_end_matches('.')
        .trim_end_matches('#')
        .trim_end_matches("()")
        .replace("().", ".")
        .replace(['#', '/'], "::")
        .replace('`', "");
    let name = name.trim_matches(':');
    if name.is_empty() { symbol } else { name }.to_owned()
}

/// The file `symbols-<n>` of `symbol`. The versions of a package share one, so that a lookup can
/// do without the version.
fn shard(symbol: &str) -> usize {
    let mut hasher = blake3::Hasher::new();
    match Symbol::parse(symbol) {
        Some(parsed) => {
            for part in [&parsed.manager, &parsed.package, &parsed.descriptors] {
                hasher.update(part.as_bytes()).update(b"\0");
            }
        }
        None => {
            hasher.update(symbol.as_bytes());
        }
    }
    usize::from(hasher.finalize().as_bytes()[0]) % SHARDS
}

fn file_name(path: &str) -> String {
    format!("file-{}", blake3::hash(path.as_bytes()).to_hex())
}

/// Whether a line of an index can hold `text` as it is.
fn is_plain(text: &str, max: usize) -> bool {
    !text.is_empty() && text.len() <= max && !text.contains(char::is_control)
}

fn is_file_path(path: &str) -> bool {
    is_plain(path, MAX_PATH_BYTES) && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

// ---------------------------------------------------------------------------------------------
// Protobuf
// ---------------------------------------------------------------------------------------------

/// The fields of a protobuf message that have a number or bytes, borrowed from it.
struct Fields<'a>(&'a [u8]);

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

impl<'a> Fields<'a> {
    fn next(&mut self) -> anyhow::Result<Option<(u32, Field<'a>)>> {
        while !self.0.is_empty() {
            let key = decode_varint(&mut self.0)?;
            let field = u32::try_from(key >> 3)?;
            match key & 7 {
                0 => return Ok(Some((field, Field::Number(decode_varint(&mut self.0)?)))),
                2 => {
                    let len = usize::try_from(decode_varint(&mut self.0)?)?;
                    ensure!(len <= self.0.len(), "a field is cut off");
                    let (bytes, rest) = self.0.split_at(len);
                    self.0 = rest;
                    return Ok(Some((field, Field::Bytes(bytes))));
                }
                // Fixed-size numbers, which SCIP has none of.
                wire @ (1 | 5) => {
                    let len = if wire == 1 { 8 } else { 4 };
                    ensure!(len <= self.0.len(), "a field is cut off");
                    self.0.advance(len);
                }
                wire => bail!("unknown wire type {wire}"),
            }
        }
        Ok(None)
    }
}

fn text(bytes: &[u8]) -> anyhow::Result<&str> {
    std::str::from_utf8(bytes).context("a text is not UTF-8")
}

struct Occurrence<'a> {
    symbol: &'a str,
    span: Span,
    definition: bool,
}

/// `None` for an occurrence without a symbol, which only colors the text, or with a bad range.
fn occurrence(bytes: &[u8]) -> anyhow::Result<Option<Occurrence<'_>>> {
    let (mut range, mut len) = ([0i32; 4], 0);
    let mut push = |value: u64| {
        if let Some(slot) = range.get_mut(len) {
            *slot = i32::try_from(value).unwrap_or(-1);
        }
        len += 1;
    };
    let (mut symbol, mut roles) = ("", 0);
    let mut fields = Fields(bytes);
    while let Some((number, field)) = fields.next()? {
        match (number, field) {
            (1, Field::Number(value)) => push(value),
            (1, Field::Bytes(mut packed)) => {
                while !packed.is_empty() {
                    push(decode_varint(&mut packed)?);
                }
            }
            (2, Field::Bytes(bytes)) => symbol = text(bytes)?,
            (3, Field::Number(value)) => roles = value,
            _ => {}
        }
    }
    let [line, column, a, b] = range;
    let span = match len {
        3 => Span(line, column, line, a),
        4 => Span(line, column, a, b),
        _ => return Ok(None),
    };
    let ordered = line >= 0 && column >= 0 && (span.2, span.3) >= (line, column) && span.3 >= 0;
    Ok(
        (ordered && is_plain(symbol, MAX_SYMBOL_BYTES)).then_some(Occurrence {
            symbol,
            span,
            definition: roles & 1 != 0,
        }),
    )
}

/// What a document says about a symbol.
struct Information<'a> {
    symbol: &'a str,
    name: Option<&'a str>,
    documentation: Option<String>,
}

fn information(bytes: &[u8]) -> anyhow::Result<Option<Information<'_>>> {
    let (mut symbol, mut name, mut signature) = ("", None, None);
    let mut documentation = String::new();
    let mut fields = Fields(bytes);
    while let Some((number, field)) = fields.next()? {
        let Field::Bytes(bytes) = field else { continue };
        match number {
            1 => symbol = text(bytes)?,
            3 if documentation.len() < MAX_DOCUMENTATION_BYTES => {
                if !documentation.is_empty() {
                    documentation.push_str("\n\n");
                }
                documentation.push_str(cut(text(bytes)?, MAX_DOCUMENTATION_BYTES));
            }
            6 => name = Some(text(bytes)?).filter(|name| is_plain(name, 256)),
            // `signature_documentation`, a document whose text is the signature.
            7 => {
                let mut fields = Fields(bytes);
                while let Some((number, field)) = fields.next()? {
                    if let (5, Field::Bytes(bytes)) = (number, field) {
                        signature = Some(text(bytes)?);
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(signature) = signature.filter(|signature| !signature.trim().is_empty()) {
        let signature = cut(signature.trim(), MAX_DOCUMENTATION_BYTES / 2);
        documentation = format!("```\n{signature}\n```\n\n{documentation}");
    }
    let documentation = cut(documentation.trim(), MAX_DOCUMENTATION_BYTES);
    Ok(is_plain(symbol, MAX_SYMBOL_BYTES).then(|| Information {
        symbol,
        name,
        documentation: (!documentation.is_empty()).then(|| documentation.to_owned()),
    }))
}

/// The start of `text` in at most `max` bytes.
fn cut(text: &str, max: usize) -> &str {
    &text[..text.floor_char_boundary(max)]
}

/// Reads the next varint of `input`, or `None` at its end.
fn read_varint(input: &mut impl Read) -> anyhow::Result<Option<u64>> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0];
        match input.read_exact(&mut byte) {
            Err(error) if error.kind() == ErrorKind::UnexpectedEof && shift == 0 => {
                return Ok(None);
            }
            result => result?,
        }
        value |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            return Ok(Some(value));
        }
    }
    bail!("a number is too long")
}

// ---------------------------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------------------------

struct Writer<'a> {
    dir: &'a Path,
    files: BufWriter<File>,
    names: BufWriter<File>,
    shards: Vec<BufWriter<File>>,
    paths: HashSet<String>,
    written: Written,
}

/// Writes the lookup files of the SCIP protobufs `indices` to the new directory `dir`. Of two
/// documents with one path the first one counts. Blocks.
pub(crate) fn write(dir: &Path, indices: &[PathBuf]) -> anyhow::Result<Written> {
    std::fs::create_dir_all(dir)?;
    let create = |name: &str| File::create(dir.join(name)).map(BufWriter::new);
    let mut writer = Writer {
        dir,
        files: create("files")?,
        names: create("names")?,
        shards: (0..SHARDS)
            .map(|n| create(&format!("symbols-{n}")))
            .collect::<Result<_, _>>()?,
        paths: HashSet::new(),
        written: Written::default(),
    };
    for index in indices {
        writer.index(index)?;
    }
    for mut file in [writer.files, writer.names]
        .into_iter()
        .chain(writer.shards)
    {
        file.flush()?;
    }
    let mut written = writer.written;
    for entry in std::fs::read_dir(dir)? {
        written.bytes += entry?.metadata()?.len();
    }
    Ok(written)
}

impl Writer<'_> {
    fn index(&mut self, path: &Path) -> anyhow::Result<()> {
        let file = File::open(path)?;
        ensure!(
            file.metadata()?.len() <= MAX_INDEX_BYTES,
            "the index is larger than {MAX_INDEX_BYTES} bytes"
        );
        let mut input = BufReader::new(file);
        let mut message = Vec::new();
        while let Some(key) = read_varint(&mut input).context("not a SCIP index")? {
            ensure!(key & 7 == 2, "not a SCIP index");
            let len = read_varint(&mut input)?.context("the index is cut off")?;
            ensure!(
                len <= MAX_MESSAGE_BYTES,
                "a document of the index is larger than {MAX_MESSAGE_BYTES} bytes"
            );
            message.clear();
            let read = (&mut input).take(len).read_to_end(&mut message)?;
            ensure!(read as u64 == len, "the index is cut off");
            match key >> 3 {
                2 => self.document(&message)?,
                // `external_symbols`: what the project uses of other packages.
                3 => {
                    if let Some(info) = information(&message)? {
                        self.documentation(&info)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn document(&mut self, message: &[u8]) -> anyhow::Result<()> {
        let (mut path, mut columns) = ("", Columns::default());
        let mut fields = Fields(message);
        while let Some((number, field)) = fields.next()? {
            match (number, field) {
                (1, Field::Bytes(bytes)) => path = text(bytes)?,
                (6, Field::Number(1)) => columns = Columns::Utf8,
                (6, Field::Number(3)) => columns = Columns::Utf32,
                _ => {}
            }
        }
        if !is_file_path(path) || self.paths.contains(path) {
            return Ok(());
        }
        ensure!(
            self.paths.len() < MAX_FILES,
            "the index has more than {MAX_FILES} files"
        );
        let id = self.paths.len();
        self.paths.insert(path.to_owned());
        match columns {
            Columns::Utf8 => writeln!(self.files, "{path}\t1")?,
            Columns::Utf16 => writeln!(self.files, "{path}")?,
            Columns::Utf32 => writeln!(self.files, "{path}\t3")?,
        }

        let mut index = FileIndex {
            columns,
            ..FileIndex::default()
        };
        let mut ids: HashMap<&str, u32> = HashMap::new();
        let mut infos = Vec::new();
        let mut fields = Fields(message);
        while let Some((number, field)) = fields.next()? {
            let Field::Bytes(bytes) = field else { continue };
            match number {
                2 => {
                    let Some(found) = occurrence(bytes)? else {
                        continue;
                    };
                    if !is_local(found.symbol) {
                        self.occurrence(id, &found)?;
                    }
                    if index.occurrences.len() == MAX_FILE_OCCURRENCES {
                        index.truncated = true;
                        continue;
                    }
                    let symbol = *ids.entry(found.symbol).or_insert_with(|| {
                        index.symbols.push(FileSymbol {
                            symbol: found.symbol.to_owned(),
                            name: None,
                            documentation: None,
                        });
                        index.symbols.len() as u32 - 1
                    });
                    index.occurrences.push(FileOccurrence {
                        symbol,
                        span: found.span,
                        definition: found.definition,
                    });
                }
                3 => infos.push(bytes),
                _ => {}
            }
        }
        for bytes in infos {
            let Some(info) = information(bytes)? else {
                continue;
            };
            if !is_local(info.symbol) {
                self.documentation(&info)?;
            }
            if let Some(id) = ids.get(info.symbol) {
                let symbol = &mut index.symbols[*id as usize];
                symbol.name = info.name.map(str::to_owned);
                if is_local(info.symbol) {
                    symbol.documentation = info.documentation;
                }
            }
        }
        let mut out = BufWriter::new(File::create(self.dir.join(file_name(path)))?);
        serde_json::to_writer(&mut out, &index)?;
        out.flush()?;
        self.written.files += 1;
        Ok(())
    }

    /// Adds an occurrence of a global symbol in the document `file`.
    fn occurrence(&mut self, file: usize, found: &Occurrence<'_>) -> anyhow::Result<()> {
        let Occurrence {
            symbol,
            span: Span(line, column, end_line, end_column),
            definition,
        } = *found;
        let kind = if definition { 'D' } else { 'R' };
        writeln!(
            self.shards[shard(symbol)],
            "{symbol}\t{kind}\t{file}\t{line}\t{column}\t{end_line}\t{end_column}"
        )?;
        if definition {
            writeln!(self.names, "{symbol}\t{file}\t{line}")?;
            self.written.definitions += 1;
            if self.written.packages.len() < MAX_PACKAGES
                && let Some(parsed) = Symbol::parse(symbol)
                && parsed.manager.len() <= 64
                && parsed.package.len() <= 256
            {
                let package = (parsed.manager, parsed.package);
                self.written.packages.insert(package);
            }
        }
        Ok(())
    }

    fn documentation(&mut self, info: &Information<'_>) -> anyhow::Result<()> {
        if let Some(documentation) = &info.documentation {
            let json = serde_json::to_string(documentation)?;
            let symbol = info.symbol;
            writeln!(self.shards[shard(symbol)], "{symbol}\tS\t{json}")?;
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

/// Calls `line` with each line of the file `name` until it returns `false`.
fn each_line(
    dir: &Path,
    name: &str,
    mut line: impl FnMut(&str) -> anyhow::Result<bool>,
) -> anyhow::Result<()> {
    let path = dir.join(name);
    let file = File::open(&path)
        .with_context(|| format!("could not open the index {}", path.display()))?;
    let (mut input, mut buffer) = (BufReader::with_capacity(64 << 10, file), String::new());
    while input.read_line(&mut buffer)? > 0 {
        if !line(buffer.trim_end_matches('\n'))? {
            break;
        }
        buffer.clear();
    }
    Ok(())
}

/// The index of the document `path`, if it has one. Blocks.
pub(crate) fn read_file(dir: &Path, path: &str) -> anyhow::Result<Option<FileIndex>> {
    match File::open(dir.join(file_name(path))) {
        Ok(file) => Ok(Some(serde_json::from_reader(BufReader::new(file))?)),
        // Not a missing index.
        Err(error) if error.kind() == ErrorKind::NotFound && dir.is_dir() => Ok(None),
        Err(error) => Err(error).context("could not open the index of a file"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Location {
    pub path: String,
    pub span: Span,
    /// What the columns of `span` count.
    pub columns: Columns,
}

/// What an index knows about a global symbol.
#[derive(Debug, Default)]
pub(crate) struct Found {
    pub definitions: Vec<Location>,
    pub references: Vec<Location>,
    pub documentation: Option<String>,
    /// Whether there are more locations than the [`MAX_LOCATIONS`] of a kind here.
    pub truncated: bool,
}

impl Found {
    /// Adds what the index of another system found.
    pub fn merge(&mut self, other: Self) {
        self.truncated |= other.truncated;
        for (list, more) in [
            (&mut self.definitions, other.definitions),
            (&mut self.references, other.references),
        ] {
            let known: HashSet<Location> = list.iter().cloned().collect();
            list.extend(
                more.into_iter()
                    .filter(|location| !known.contains(location)),
            );
            self.truncated |= list.len() > MAX_LOCATIONS;
            list.truncate(MAX_LOCATIONS);
        }
        if self.documentation.is_none() {
            self.documentation = other.documentation;
        }
    }
}

/// Looks up the global `symbol`. With `any_version`, one that the index does not define may have
/// another package version there. Blocks.
pub(crate) fn find(dir: &Path, symbol: &str, any_version: bool) -> anyhow::Result<Found> {
    #[derive(Default)]
    struct Raw {
        definitions: Vec<(usize, Span)>,
        references: Vec<(usize, Span)>,
        documentation: Option<String>,
        truncated: bool,
    }
    let wanted = any_version.then(|| Symbol::parse(symbol)).flatten();
    let (mut exact, mut other) = (Raw::default(), Raw::default());
    // The version that `other` is about: the first one defined.
    let mut version = String::new();
    each_line(dir, &format!("symbols-{}", shard(symbol)), |line| {
        let mut parts = line.splitn(3, '\t');
        let (Some(name), Some(kind), Some(rest)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("a line of the index is cut off");
        };
        let raw = if name == symbol {
            &mut exact
        } else if wanted.is_some()
            && (version == name || (version.is_empty() && Symbol::parse(name) == wanted))
        {
            if version.is_empty() {
                version = name.to_owned();
            }
            &mut other
        } else {
            return Ok(true);
        };
        let list = match kind {
            "S" => {
                raw.documentation = Some(serde_json::from_str(rest)?);
                return Ok(true);
            }
            "D" => &mut raw.definitions,
            _ => &mut raw.references,
        };
        if list.len() == MAX_LOCATIONS {
            raw.truncated = true;
            return Ok(true);
        }
        let mut numbers = rest.split('\t').map(str::parse::<i32>);
        let mut number = || {
            numbers
                .next()
                .context("a line of the index is cut off")?
                .map_err(anyhow::Error::from)
        };
        let file = usize::try_from(number()?)?;
        list.push((file, Span(number()?, number()?, number()?, number()?)));
        Ok(true)
    })?;
    let raw = if exact.definitions.is_empty() && !other.definitions.is_empty() {
        other
    } else {
        exact
    };
    let paths = paths(
        dir,
        raw.definitions
            .iter()
            .chain(&raw.references)
            .map(|(file, _)| *file),
    )?;
    let locate = |list: Vec<(usize, Span)>| {
        list.into_iter()
            .filter_map(|(file, span)| {
                let (path, columns) = paths.get(&file)?.clone();
                Some(Location {
                    path,
                    span,
                    columns,
                })
            })
            .collect()
    };
    Ok(Found {
        definitions: locate(raw.definitions),
        references: locate(raw.references),
        documentation: raw.documentation,
        truncated: raw.truncated,
    })
}

/// The paths of the documents with these `ids`, and what their columns count.
fn paths(
    dir: &Path,
    ids: impl Iterator<Item = usize>,
) -> anyhow::Result<BTreeMap<usize, (String, Columns)>> {
    let wanted: BTreeSet<usize> = ids.collect();
    let mut found = BTreeMap::new();
    let Some(last) = wanted.last() else {
        return Ok(found);
    };
    let mut id = 0;
    each_line(dir, "files", |line| {
        if wanted.contains(&id) {
            let (path, columns) = match line.split_once('\t') {
                None => (line, Columns::Utf16),
                Some((path, "1")) => (path, Columns::Utf8),
                Some((path, "3")) => (path, Columns::Utf32),
                Some(_) => bail!("a file of the index has unknown columns"),
            };
            found.insert(id, (path.to_owned(), columns));
        }
        id += 1;
        Ok(id <= *last)
    })?;
    Ok(found)
}

/// A definition that a search found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Match {
    pub symbol: String,
    pub name: String,
    pub path: String,
    pub line: i32,
}

/// The `limit` definitions whose names match `query` best: the name itself, then ones that start
/// with it, then ones in a container that does, then the rest that contain it. Of a symbol that
/// several of `dirs` define, the first one counts. Blocks.
pub(crate) fn search(dirs: &[PathBuf], query: &str, limit: usize) -> anyhow::Result<Vec<Match>> {
    let query = query.to_lowercase();
    // At most `limit` entries, in order.
    let mut best: BTreeSet<(u8, usize, String, String, usize, usize, i32)> = BTreeSet::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (index, dir) in dirs.iter().enumerate() {
        each_line(dir, "names", |line| {
            let mut parts = line.split('\t');
            let (Some(symbol), Some(file), Some(at)) = (parts.next(), parts.next(), parts.next())
            else {
                bail!("a line of the index is cut off");
            };
            let name = display_name(symbol);
            let lower = name.to_lowercase();
            // rust-analyzer calls a method `impl#[Reader]read().`.
            let leaf = lower.rsplit([':', '.', ']']).next().unwrap_or(&lower);
            let rank = if leaf == query {
                0
            } else if leaf.starts_with(&query) {
                1
            } else if lower.starts_with(&query) {
                2
            } else if lower.contains(&query) {
                3
            } else {
                return Ok(true);
            };
            let entry = (
                rank,
                name.len(),
                name,
                symbol.to_owned(),
                index,
                file.parse()?,
                at.parse()?,
            );
            if (best.len() == limit && best.last().is_some_and(|last| entry >= *last))
                || seen.contains(symbol)
            {
                return Ok(true);
            }
            seen.insert(symbol.to_owned());
            best.insert(entry);
            if best.len() > limit
                && let Some((_, _, _, symbol, ..)) = best.pop_last()
            {
                seen.remove(&symbol);
            }
            Ok(true)
        })?;
    }
    let mut paths_of = Vec::with_capacity(dirs.len());
    for (index, dir) in dirs.iter().enumerate() {
        let found = best.iter().filter(|entry| entry.4 == index);
        paths_of.push(paths(dir, found.map(|entry| entry.5))?);
    }
    Ok(best
        .into_iter()
        .filter_map(|(_, _, name, symbol, index, file, line)| {
            let path = paths_of[index].get(&file)?.0.clone();
            Some(Match {
                symbol,
                name,
                path,
                line,
            })
        })
        .collect())
}

/// The column in UTF-16 units, as browsers count, of the column `at` of `line`, which counts
/// `columns`.
pub(crate) fn utf16_column(line: &str, at: i32, columns: Columns) -> i32 {
    let Ok(at_unit) = usize::try_from(at) else {
        return at;
    };
    if columns == Columns::Utf16 || line.is_ascii() {
        return at;
    }
    let mut units = 0;
    let mut passed = 0;
    for c in line.chars() {
        if passed >= at_unit {
            break;
        }
        passed += if columns == Columns::Utf8 {
            c.len_utf8()
        } else {
            1
        };
        units += c.len_utf16() as i32;
    }
    units
}

#[cfg(test)]
mod tests {
    use prost::Message as _;

    use super::*;
    use crate::tests::scip::{document, index};

    fn stored(index: &crate::tests::scip::IndexProto) -> (tempfile::TempDir, Written) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("index.scip");
        std::fs::write(&file, index.encode_to_vec()).unwrap();
        let written = write(&dir.path().join("index"), &[file]).unwrap();
        (dir, written)
    }

    #[test]
    fn symbols_are_read_as_their_grammar_says() {
        let symbol = Symbol::parse("scip-x my  manager @a/b 1.0  beta src/`a b.ts`/f().").unwrap();
        assert_eq!(symbol.manager, "my manager");
        assert_eq!(symbol.package, "@a/b");
        assert_eq!(symbol.descriptors, "src/`a b.ts`/f().");
        for unnamed in ["local 0", "x . . . f().", "x cargo a 1", ""] {
            assert_eq!(Symbol::parse(unnamed), None, "{unnamed}");
        }
        assert_eq!(
            display_name("x cargo a 1 auth/Token#verify()."),
            "auth::Token::verify"
        );
        assert_eq!(display_name("local 0"), "local 0");
    }

    #[test]
    fn a_lookup_returns_a_limited_number_of_locations() {
        let symbol = "x cargo a 1 f().";
        let uses: Vec<_> = (0..600).map(|line| (line, 0, 1, symbol, false)).collect();
        let (dir, written) = stored(&index(vec![
            document("a.rs", &[(0, 0, 1, symbol, true)]),
            document("b.rs", &uses),
            // Not files of a project.
            document("../c.rs", &uses),
            document("/d.rs", &uses),
            document("a.rs", &uses),
        ]));
        assert_eq!((written.files, written.definitions), (2, 1));
        assert_eq!(written.packages, [("cargo".into(), "a".into())].into());
        let found = find(&dir.path().join("index"), symbol, false).unwrap();
        assert_eq!(found.definitions.len(), 1);
        assert_eq!(found.references.len(), MAX_LOCATIONS);
        assert!(found.truncated);
        assert!(found.references.iter().all(|at| at.path == "b.rs"));
    }

    #[test]
    fn a_search_ranks_names() {
        let names = [
            "auth/verify().",
            "verify/other().",
            "auth/reverify().",
            "auth/verify_all().",
            "impl#[Token][`Check<T>`]verify().",
            "impl#[Verify]new().",
            "x().",
        ];
        let symbols: Vec<String> = names
            .iter()
            .map(|name| format!("x cargo a 1 {name}"))
            .collect();
        let occurrences: Vec<_> = symbols
            .iter()
            .map(|symbol| (3, 0, 1, symbol.as_str(), true))
            .collect();
        let (dir, _) = stored(&index(vec![document("a.rs", &occurrences)]));
        let dir = dir.path().join("index");
        let names = |limit| {
            let found = search(std::slice::from_ref(&dir), "Verify", limit).unwrap();
            found
                .into_iter()
                .map(|found| found.name)
                .collect::<Vec<_>>()
        };
        let ranked = [
            "auth::verify",
            "impl::[Token][Check<T>]verify",
            "auth::verify_all",
            "verify::other",
            "auth::reverify",
            "impl::[Verify]new",
        ];
        assert_eq!(names(10), ranked);
        assert_eq!(names(2), ranked[..2]);
    }

    #[test]
    fn a_broken_index_is_refused() {
        let good = index(vec![document(
            "a.rs",
            &[(0, 0, 1, "x cargo a 1 f().", true)],
        )])
        .encode_to_vec();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("index.scip");
        for (n, bytes) in [
            &good[..good.len() - 1],
            b"not an index",
            // A document of 4 GiB.
            &[0x12, 0xff, 0xff, 0xff, 0xff, 0x0f],
            // A path that is not UTF-8.
            &[0x12, 0x03, 0x0a, 0x01, 0xff],
        ]
        .into_iter()
        .enumerate()
        {
            std::fs::write(&file, bytes).unwrap();
            assert!(
                write(&dir.path().join(n.to_string()), &[file.clone()]).is_err(),
                "{n}"
            );
        }
    }
}
