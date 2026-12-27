//! Keeps the secret values that a job got out of its log, which everyone who can read the project may
//! open. Only those: for any other secret, a mask would confirm the guess of whoever wrote the job's code.

use std::collections::BTreeSet;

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

/// The end of a log without the secrets of an effect.
pub(crate) struct MaskedLog {
    /// Longest first, so that a secret containing another one is replaced as a whole.
    secrets: Vec<Vec<u8>>,
    /// Output that may end in the start of a secret.
    pending: Vec<u8>,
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
        Self::of(secrets)
    }

    fn of(secrets: BTreeSet<String>) -> Self {
        let mut secrets: Vec<Vec<u8>> = secrets.into_iter().map(String::into_bytes).collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        Self {
            secrets,
            pending: Vec::new(),
            tail: Vec::new(),
            truncated: false,
        }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) {
        self.pending.extend_from_slice(bytes);
        self.replace();
        let held = self
            .secrets
            .iter()
            .map(|secret| cut_secret(&self.pending, secret))
            .max();
        self.keep(self.pending.len() - held.unwrap_or(0));
    }

    pub(crate) fn line(&mut self, text: &str) {
        if self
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
        self.keep(self.pending.len());
        self.render()
    }

    fn replace(&mut self) {
        for secret in &self.secrets {
            let mut from = 0;
            while let Some(at) = find(&self.pending[from..], secret) {
                let start = from + at;
                self.pending
                    .splice(start..start + secret.len(), MASK.iter().copied());
                from = start + MASK.len();
            }
        }
    }

    fn keep(&mut self, count: usize) {
        self.tail.extend(self.pending.drain(..count));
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
    let mut log = MaskedLog::of(secrets);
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

/// How much of the end of `text` may be the start of `secret`.
fn cut_secret(text: &[u8], secret: &[u8]) -> usize {
    let longest = text.len().min(secret.len() - 1);
    (1..=longest)
        .rev()
        .find(|&length| text.ends_with(&secret[..length]))
        .unwrap_or(0)
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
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
