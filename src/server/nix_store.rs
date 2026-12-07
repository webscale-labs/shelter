//! Nix store paths and Nix's base32 text, checked as `libstore` checks them
//! (`src/libstore/path.cc`).

pub const STORE_DIR: &str = "/nix/store";

/// Nix's base32 digits, without `e`, `o`, `t`, and `u`.
const NIX32: &[u8; 32] = b"0123456789abcdfghijklmnpqrsvwxyz";

/// The digits of a store path's hash part (160 bits).
pub const HASH_LEN: usize = 32;

/// The digits of a SHA-256 hash.
pub const SHA256_LEN: usize = 52;

/// `StorePath::MaxPathLen`: the longest name after a store path's hash part.
const MAX_NAME_LEN: usize = 211;

/// Whether `text` is `len` Nix base32 digits.
pub fn is_nix32(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|byte| NIX32.contains(&byte))
}

/// Nix's base32 text of `bytes`: 5-bit groups from the last bit, so the text reads backwards.
pub fn nix32(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let len = (bytes.len() * 8 - 1) / 5 + 1;
    (0..len)
        .rev()
        .map(|n| {
            let (index, offset) = (n * 5 / 8, n * 5 % 8);
            let mut value = u16::from(bytes[index]) >> offset;
            if let Some(&next) = bytes.get(index + 1) {
                value |= u16::from(next) << (8 - offset);
            }
            char::from(NIX32[usize::from(value & 0x1f)])
        })
        .collect()
}

/// Whether `byte` may appear in a store path name.
pub fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"+-._?=".contains(&byte)
}

fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LEN
        && name.bytes().all(is_name_byte)
        && !matches!(name.split('-').next(), Some("." | ".."))
}

/// `path` without its `/nix/store/` prefix.
pub fn base_name(path: &str) -> Option<&str> {
    path.strip_prefix(STORE_DIR)?.strip_prefix('/')
}

/// The hash part and the name of `path`, when it is a valid `/nix/store/<hash>-<name>`.
pub fn parse(path: &str) -> Option<(&str, &str)> {
    let (hash, name) = base_name(path)?.split_once('-')?;
    (is_nix32(hash, HASH_LEN) && is_name(name)).then_some((hash, name))
}

pub fn is_store_path(path: &str) -> bool {
    parse(path).is_some()
}

/// Whether `path` is a store path of a derivation: its name ends with `.drv`.
pub fn is_drv_path(path: &str) -> bool {
    parse(path).is_some_and(|(_, name)| {
        name.strip_suffix(".drv")
            .is_some_and(|stem| !stem.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nix32_matches_nix_for_a_sha256() {
        use sha2::Digest as _;
        // `nix hash file --type sha256 --base32` of the empty file.
        assert_eq!(
            nix32(&sha2::Sha256::digest(b"")),
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"
        );
    }

    #[test]
    fn store_paths_are_checked_as_nix_checks_them() {
        let hash = "754mnxiiif3q5jm5qvczm0a0d50bp9zf";
        assert_eq!(
            parse(&format!("/nix/store/{hash}-glibc-2.44-57")),
            Some((hash, "glibc-2.44-57"))
        );
        assert!(is_store_path(&format!(
            "/nix/store/{hash}-{}",
            "a".repeat(211)
        )));
        assert!(!is_store_path(&format!(
            "/nix/store/{hash}-{}",
            "a".repeat(212)
        )));
        for name in ["", ".", "..", ".-x", "..-x", "a/b", "a b", "x^*"] {
            assert!(
                !is_store_path(&format!("/nix/store/{hash}-{name}")),
                "{name:?}"
            );
        }
        assert!(is_store_path(&format!("/nix/store/{hash}-.x")));
        assert!(!is_store_path("/nix/store/xxx-glibc"));
        assert!(!is_store_path(
            "/nix/storeX/754mnxiiif3q5jm5qvczm0a0d50bp9zf-glibc"
        ));
        assert!(!is_store_path("/etc/passwd"));
        assert!(is_drv_path(&format!("/nix/store/{hash}-demo.drv")));
        assert!(!is_drv_path(&format!("/nix/store/{hash}-demo")));
        assert!(is_nix32(
            "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73",
            SHA256_LEN
        ));
        assert!(!is_nix32(&"a".repeat(51), SHA256_LEN));
        assert!(!is_nix32(&"e".repeat(52), SHA256_LEN));
    }
}
