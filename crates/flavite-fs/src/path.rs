//! Path safety utilities — minimal implementation for now (§4.8, §4.16.2).

use std::path::{Component, Path, PathBuf};
use unicode_normalization::UnicodeNormalization;

/// Check if a path contains any non-normal components or absolute paths.
pub fn has_non_normal_components(path: &Path) -> bool {
    path.components().any(|c| {
        matches!(
            c,
            Component::RootDir | Component::CurDir | Component::ParentDir | Component::Prefix(_)
        )
    })
}

/// Lexical canonicalization (no symlink resolution).
pub fn lexical_canonicalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            Component::Prefix(_) => {}
        }
    }
    out
}

/// Validate a vault-relative path before it is used as an encoded key or
/// passed to the operating system. This rejects Windows path spellings on all
/// platforms so a vault moved between operating systems has the same safety
/// boundary.
pub fn validate_vault_relative(path: &Path) -> Result<String, String> {
    if path.is_absolute() || has_non_normal_components(path) {
        return Err("path must be relative and contain only normal components".into());
    }
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    let mut parts = Vec::new();
    for component in path.components() {
        let Component::Normal(part) = component else {
            continue;
        };
        #[cfg(unix)]
        let part = std::str::from_utf8(part.as_bytes())
            .map_err(|_| "path contains a non-UTF-8 component")?;
        #[cfg(not(unix))]
        let part = part
            .to_str()
            .ok_or("path contains a non-Unicode component")?;
        if part.is_empty() || part.contains(':') || part.contains('\\') {
            return Err("path contains an ADS or platform path separator".into());
        }
        if part.ends_with('.') || part.ends_with(' ') {
            return Err("path component ends in a dot or space".into());
        }
        let base = part
            .split('.')
            .next()
            .unwrap_or(part)
            .trim_end_matches([' ', '.']);
        let upper = base.to_ascii_uppercase();
        if matches!(
            upper.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
        ) || (upper.len() == 4
            && (upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0')
            || (upper.len() == 4
                && (upper.starts_with("COM") || upper.starts_with("LPT"))
                && matches!(upper.as_bytes()[3], 0xb9 | 0xb2 | 0xb3))
            || base
                .strip_prefix("COM")
                .is_some_and(|suffix| matches!(suffix, "¹" | "²" | "³"))
            || base
                .strip_prefix("LPT")
                .is_some_and(|suffix| matches!(suffix, "¹" | "²" | "³"))
        {
            return Err("path contains a Windows reserved device name".into());
        }
        // Windows short-name aliases are ambiguous and can address a different
        // file from the spelling stored in the vault.
        let stem = base.split('.').next().unwrap_or(base);
        if stem.contains('~')
            && stem
                .rsplit_once('~')
                .is_some_and(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err("path contains an 8.3 short-name form".into());
        }
        parts.push(part.nfc().collect::<String>());
    }
    Ok(parts.join("/"))
}

/// The canonical path-identity fold (windows-support spec D-6): Unicode
/// lowercase (locale-independent `str::to_lowercase`; context-free per
/// character — no final-sigma rule) followed by NFC normalization.
///
/// This MUST byte-match `flavite_syntax::text::fold_key`, which the index
/// layer uses for link/stem/id keys — `path_key` values already stored by
/// pool writers were produced by that function, so the order here
/// (lowercase-then-NFC, *not* NFC-then-lowercase) is deliberate: deployed
/// key bytes win over the spec's initial wording, and an equivalence test
/// in `flavite-index` pins the two implementations together. The two
/// crates cannot share the function (layering: `flavite-fs` has no
/// internal deps, `flavite-syntax` must stay IO-free), hence the pin.
///
/// Applied per component by `encode_path_key` implementations (via folding
/// the `validate_vault_relative` output whole-string — `/` boundaries make
/// whole-string and per-component folds identical).
#[must_use]
pub fn fold_path_key(s: &str) -> String {
    s.to_lowercase().nfc().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_portability_and_traversal_hazards() {
        for bad in [
            "../note.md",
            "C:/note.md",
            "note.md:stream",
            "\\\\?\\C:\\note.md",
            "notes~1.md",
            "CON",
            "nul.txt",
            "LPT9.log",
            "COM¹.txt",
            "name.",
            "name ",
        ] {
            assert!(validate_vault_relative(Path::new(bad)).is_err(), "{bad:?}");
        }
        for good in ["notes/a.md", "COM0.txt", "normal~draft.md"] {
            assert!(validate_vault_relative(Path::new(good)).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn fold_path_key_matches_deployed_semantics() {
        // Corpus pinned against finicky Unicode behavior; the index
        // equivalence test asserts these equal flavite_syntax fold_key.
        assert_eq!(fold_path_key("Notes/A.MD"), "notes/a.md");
        assert_eq!(fold_path_key("CAFÉ.md"), "café.md");
        assert_eq!(fold_path_key("e\u{301}.md"), "é.md", "NFC after lowercase");
        assert_eq!(
            fold_path_key("İ.md"),
            "i̇.md",
            "U+0130 lowercases to i+combining dot"
        );
        assert_eq!(
            fold_path_key("ΣΣ.md"),
            "σσ.md",
            "no final-sigma special case in Rust lowercase"
        );
        assert_eq!(fold_path_key("Å.md"), "å.md");
        // Idempotent and ASCII-stable where identity already folded.
        assert_eq!(fold_path_key("notes/a.md"), "notes/a.md");
        assert_eq!(
            fold_path_key(&fold_path_key("Notes/É.md")),
            fold_path_key("Notes/É.md")
        );
    }

    #[test]
    fn normalizes_unicode_to_nfc() {
        assert_eq!(
            validate_vault_relative(Path::new("cafe\u{301}/note.md")).unwrap(),
            "café/note.md"
        );
    }
}
