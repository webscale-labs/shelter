//! Keeps the secret values that a job or an app got out of its log, which others may read. Only those: for
//! any other secret, a mask would confirm the guess of whoever wrote the code.

use std::collections::BTreeSet;
use std::ops::Range;

use aho_corasick::Anchored;
use aho_corasick::automaton::{Automaton as _, StateID};
use aho_corasick::nfa::noncontiguous::NFA;
use base64::Engine as _;
use shelter_proto::runner::EffectJobConfig;

use crate::MAX_LOG_BYTES;

const MASK: &[u8] = b"***";
pub(crate) const TRUNCATED: &str = "[Earlier output truncated]\n";
/// Shorter values would mask ordinary words.
const MIN_SECRET: usize = 4;
/// A line of a longer value, such as a PEM file, is masked from this length on. A shorter one can be
/// ordinary text, or easy to guess for whoever has a say in what an effect prints.
const MIN_LINE: usize = 16;
/// The same for the value in a line like `KEY=value`: an effect prints it without the key.
const MIN_VALUE: usize = 8;

/// Replaces secrets in the output of a program, however that is cut into pieces.
pub struct Mask {
    automaton: NFA,
    /// By the ID of a state of the automaton.
    ends: Vec<End>,
    state: StateID,
    /// The end of the output that may be the start of a secret. It isn't passed on yet.
    pending: Vec<u8>,
    /// The secrets in `pending`, in order. Those that overlap are one.
    found: Vec<Range<usize>>,
    /// The first of `found` began before `pending`, and its mask is passed on.
    is_masked: bool,
}

/// What the output ends with in a state.
#[derive(Clone, Copy, Default)]
struct End {
    /// The bytes that may be the start of a secret.
    start: u32,
    /// Those of the longest secret, or 0.
    secret: u32,
}

impl Mask {
    /// For the `values` that a program got, in all the forms that it easily turns them into.
    pub fn new<'a>(values: impl IntoIterator<Item = &'a str>) -> Self {
        let mut secrets = BTreeSet::new();
        for value in values {
            add(&mut secrets, value);
        }
        Self::of(&secrets)
    }

    fn of(secrets: &BTreeSet<String>) -> Self {
        let automaton = NFA::new(secrets).expect("secrets have far less than 2 GiB");
        let first = automaton.start_state(Anchored::No);
        let first = first.expect("this automaton can always start anywhere");
        let mut ends = vec![End::default(); first.as_usize() + 1];
        for secret in secrets {
            let mut state = first;
            for (start, byte) in (1..).zip(secret.bytes()) {
                state = automaton.next_state(Anchored::No, state, byte);
                let id = state.as_usize();
                if id >= ends.len() {
                    ends.resize(id + 1, End::default());
                }
                if ends[id].start == 0 {
                    let matches = if automaton.is_match(state) {
                        automaton.match_len(state)
                    } else {
                        0
                    };
                    let matches = (0..matches).map(|index| automaton.match_pattern(state, index));
                    let lengths = matches.map(|secret| automaton.pattern_len(secret) as u32);
                    ends[id] = End {
                        start,
                        secret: lengths.max().unwrap_or(0),
                    };
                }
            }
        }
        Self {
            automaton,
            ends,
            state: first,
            pending: Vec::new(),
            found: Vec::new(),
            is_masked: false,
        }
    }

    /// Gives `out` the output up to `bytes` without secrets, but for an end that may be the start of one.
    pub fn push(&mut self, bytes: &[u8], mut out: impl FnMut(&[u8])) {
        if self.automaton.patterns_len() == 0 {
            return out(bytes);
        }
        let before = self.pending.len();
        self.pending.extend_from_slice(bytes);
        for (end, byte) in (before + 1..).zip(bytes) {
            self.state = self.automaton.next_state(Anchored::No, self.state, *byte);
            let secret = self.ends[self.state.as_usize()].secret;
            if secret > 0 {
                self.mark(end, secret);
            }
        }
        let held = self.ends[self.state.as_usize()].start as usize;
        self.pass_on(self.pending.len() - held, out);
    }

    /// Gives `out` the rest of the output, which has ended. Nothing may follow.
    fn finish(&mut self, out: impl FnMut(&[u8])) {
        self.pass_on(self.pending.len(), out);
    }

    /// The same for output that may have been cut anywhere, also within a secret.
    pub fn cut(&mut self, out: impl FnMut(&[u8])) {
        let held = self.ends[self.state.as_usize()].start;
        if held as usize >= MIN_SECRET {
            self.mark(self.pending.len(), held);
        }
        self.finish(out);
    }

    /// `text` without secrets. It has nothing to do with what comes before or after it.
    pub fn whole(&mut self, text: &str) -> String {
        let mut masked = Vec::with_capacity(text.len());
        self.push(text.as_bytes(), |text| masked.extend_from_slice(text));
        self.finish(|text| masked.extend_from_slice(text));
        let first = self.automaton.start_state(Anchored::No);
        self.state = first.expect("this automaton can always start anywhere");
        self.is_masked = false;
        String::from_utf8_lossy(&masked).into_owned()
    }

    /// Notes a secret of `length` bytes that ends at `end` of `pending`, after all others.
    fn mark(&mut self, end: usize, length: u32) {
        let mut start = end - length as usize;
        while let Some(last) = self.found.pop_if(|last| last.end > start) {
            start = start.min(last.start);
        }
        self.found.push(start..end);
    }

    /// Gives `out` the first `count` bytes of `pending`. No secret that is found later begins there.
    fn pass_on(&mut self, count: usize, mut out: impl FnMut(&[u8])) {
        let mut done = 0;
        for secret in &self.found {
            if secret.start > count {
                break;
            }
            if !std::mem::take(&mut self.is_masked) {
                out(&self.pending[done..secret.start]);
                out(MASK);
            }
            done = secret.end;
        }
        if done < count {
            out(&self.pending[done..count]);
        }
        self.is_masked = done > count;
        self.pending.drain(..count);
        self.found.retain_mut(|secret| {
            *secret = secret.start.saturating_sub(count)..secret.end.saturating_sub(count);
            secret.end > 0
        });
    }
}

/// The end of a log without the secrets of an effect.
pub(crate) struct MaskedLog {
    mask: Mask,
    tail: Vec<u8>,
    truncated: bool,
}

impl MaskedLog {
    pub(crate) fn new(config: &EffectJobConfig) -> Self {
        let mut secrets = BTreeSet::new();
        if let Ok(serde_json::Value::Object(files)) = serde_json::from_str(&config.secrets_json) {
            for (name, secret) in &files {
                // The others only have placeholders.
                if config.enters_vm_secrets.contains(name) {
                    strings(&secret["data"], &mut |text| add(&mut secrets, text));
                }
            }
        }
        for rule in &config.http_rules {
            add_header(&mut secrets, &rule.real_value);
        }
        for key in &config.ssh_keys {
            add(&mut secrets, &key.private_key);
        }
        Self::of(&secrets)
    }

    fn of(secrets: &BTreeSet<String>) -> Self {
        Self {
            mask: Mask::of(secrets),
            tail: Vec::new(),
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        let tail = &mut self.tail;
        self.mask.push(bytes, |text| tail.extend_from_slice(text));
        self.trim();
    }

    pub(crate) fn line(&mut self, text: &str) {
        if self
            .mask
            .pending
            .last()
            .or(self.tail.last())
            .is_some_and(|&last| last != b'\n')
        {
            self.push(b"\n");
        }
        self.push(text.as_bytes());
        self.push(b"\n");
    }

    /// The log so far. What could be the start of a secret is left out until more output decides.
    pub(crate) fn render(&self) -> String {
        let text = String::from_utf8_lossy(&self.tail);
        if self.truncated {
            format!("{TRUNCATED}{text}")
        } else {
            text.into_owned()
        }
    }

    pub(crate) fn finish(mut self) -> String {
        let tail = &mut self.tail;
        self.mask.finish(|text| tail.extend_from_slice(text));
        self.trim();
        self.render()
    }

    fn trim(&mut self) {
        let overflow = self.tail.len().saturating_sub(MAX_LOG_BYTES);
        if overflow > 0 {
            self.tail.drain(..overflow);
            self.truncated = true;
        }
    }
}

/// The `message` of a source fetch that used credentials with the header `values`, without them. For
/// nothing that the project's code printed: it doesn't get them.
pub fn mask_fetch_error<'a>(message: &str, values: impl IntoIterator<Item = &'a str>) -> String {
    let mut secrets = BTreeSet::new();
    for value in values {
        add_header(&mut secrets, value);
    }
    let mut log = MaskedLog::of(&secrets);
    log.push(message.as_bytes());
    log.finish()
}

/// Adds the value of an HTTP header, and the token of one like `Bearer TOKEN`.
fn add_header(secrets: &mut BTreeSet<String>, value: &str) {
    add(secrets, value);
    if let Some((_, token)) = value.split_once(' ') {
        add(secrets, token);
    }
}

fn strings(value: &serde_json::Value, each: &mut impl FnMut(&str)) {
    match value {
        serde_json::Value::String(text) => each(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| strings(item, each)),
        serde_json::Value::Object(fields) => fields.values().for_each(|item| strings(item, each)),
        _ => {}
    }
}

/// Adds `value` and the forms a script easily turns it into.
fn add(secrets: &mut BTreeSet<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.len() < MIN_SECRET {
        return;
    }
    secrets.insert(trimmed.to_owned());
    for text in [value, trimmed] {
        secrets.insert(base64::engine::general_purpose::STANDARD.encode(text));
    }
    // The armor of a key is no secret.
    let lines = trimmed.lines().map(str::trim);
    for line in lines.filter(|line| !line.starts_with("-----")) {
        if line.len() >= MIN_LINE {
            secrets.insert(line.to_owned());
        }
        // An environment, INI, YAML or `.netrc` file.
        let assigned = line.split_once(['=', ':']).map(|(_, value)| value.trim());
        // What some formats take for a comment, others take for the rest of the value.
        let uncommented = assigned.and_then(|value| {
            let marks = [" #", "\t#", " ;", "\t;"];
            let end = marks.iter().filter_map(|mark| value.find(mark)).min()?;
            Some(value[..end].trim_end())
        });
        let words = line.split_ascii_whitespace();
        let words = words.filter(|word| word.len() >= MIN_LINE);
        // As in `export A=1 B=2`.
        let inner = words
            .clone()
            .filter_map(|word| Some(word.split_once('=')?.1));
        let values = assigned.into_iter().chain(uncommented);
        for value in values.chain(words).chain(inner) {
            let plain = value.trim_end_matches([',', ';']);
            let plain = plain.trim_matches(['"', '\'']);
            for value in [value, plain] {
                if value.len() >= MIN_VALUE {
                    secrets.insert(value.to_owned());
                    secrets.insert(base64::engine::general_purpose::STANDARD.encode(value));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log(secrets: &[&str]) -> MaskedLog {
        let config = EffectJobConfig {
            secrets_json: serde_json::json!({
                "file": { "kind": "Secret", "data": { "value": secrets } },
                "other": { "kind": "Secret", "data": { "token": "placeholder" } },
            })
            .to_string(),
            enters_vm_secrets: vec!["file".into()],
            ..EffectJobConfig::default()
        };
        MaskedLog::new(&config)
    }

    #[test]
    fn a_secret_split_between_two_reads_is_masked() {
        let mut log = log(&[
            "hunter22",
            "-----BEGIN KEY-----\nAAAABBBBCCCCDDDD\n-----END KEY-----",
        ]);
        log.push(b"password=hunt");
        assert!(!log.render().contains("hunt"));
        log.push(b"er22 placeholder\nAAAABBBB");
        log.push(b"CCCCDDDD\n");
        log.push(
            base64::engine::general_purpose::STANDARD
                .encode("hunter22")
                .as_bytes(),
        );
        assert_eq!(log.finish(), "password=*** placeholder\n***\n***");
    }

    #[test]
    fn secrets_that_overlap_are_masked_as_a_whole() {
        for (secrets, pieces, masked) in [
            (
                &["abcdefgh", "ghijklmn"][..],
                &["abcdefgh", "ijkl", "mn."][..],
                "***.",
            ),
            (&["abcdefgh", "cdef"], &["abcdefgh abcdef"], "*** ab***"),
            // The shorter one is there first.
            (
                &["hunter22", "hunter22-too"],
                &["hunter22", "-too."],
                "***.",
            ),
            (
                &["hunter22", "hunter22-too"],
                &["hunter22-t", "wo"],
                "***-two",
            ),
            (
                &["hunter22"],
                &["hunter22hunt", "er22hunter"],
                "******hunter",
            ),
        ] {
            let mut log = log(secrets);
            for piece in pieces {
                log.push(piece.as_bytes());
                assert!(masked.starts_with(&log.render()), "{}", log.render());
            }
            assert_eq!(log.finish(), masked);
        }
    }

    #[test]
    fn a_short_line_of_a_file_is_no_secret() {
        let mut log = log(&["region = eu\naws_secret_access_key = 0123456789"]);
        log.push(b"region = eu\naws_secret_access_key = 0123456789\n");
        log.push(b"region = eu, from the README");
        assert_eq!(log.finish(), "***\nregion = eu, from the README");
    }

    #[test]
    fn the_values_in_a_file_are_masked_without_their_keys() {
        let mut log = log(&[
            "export AWS_SECRET_ACCESS_KEY=\"wJalrXUtnFEMI/K7MDENG\"\nregion = eu",
            "token: hunter2-hunter2",
            "A_KEY=quoted-no-1 # rotated in May\nB_KEY='with spaces' ; old\nexport C=1 D_KEY=second-of-two E=2",
            "machine example.org login ci password 0123456789abcdef",
        ]);
        log.push(b"+ curl -H wJalrXUtnFEMI/K7MDENG\n[hunter2-hunter2] 0123456789abcdef\n");
        let encoded = base64::engine::general_purpose::STANDARD.encode("hunter2-hunter2");
        log.push(format!("{encoded} in eu for example.org\n").as_bytes());
        log.push(b"quoted-no-1, with spaces, second-of-two\n");
        assert_eq!(
            log.finish(),
            "+ curl -H ***\n[***] ***\n*** in eu for example.org\n***, ***, ***\n"
        );
    }

    #[test]
    fn a_fetch_error_names_no_credential() {
        let error = "401 for Authorization: Bearer glpat-0123 (glpat-0123)";
        assert_eq!(
            mask_fetch_error(error, ["Bearer glpat-0123"]),
            "401 for Authorization: *** (***)"
        );
    }

    #[test]
    fn a_secret_at_the_cut_of_a_long_log_leaves_no_rest() {
        let mut log = log(&["0123456789abcdef"]);
        for _ in 0..(MAX_LOG_BYTES / 16 + 3) {
            log.push(b"0123456789abcdef");
        }
        log.push(&vec![b'x'; MAX_LOG_BYTES - 2]);
        let text = log.finish();
        assert!(text.starts_with(TRUNCATED) && text.len() == TRUNCATED.len() + MAX_LOG_BYTES);
        assert!(!text.contains("abcdef"));
    }
}
