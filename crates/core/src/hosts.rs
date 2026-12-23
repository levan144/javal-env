//! Managed blocks in the system hosts file.
//!
//! The helper service (`javal-env-helper`) is the only writer. Each Windows
//! user gets their own block, keyed by SID, so two people on one computer do
//! not overwrite each other's names:
//!
//! ```text
//! # BEGIN javal-env S-1-5-21-...
//! 127.0.0.1 shop.test
//! # END javal-env S-1-5-21-...
//! ```
//!
//! Only names under `.test` and `.localhost` are accepted, and they always
//! point at loopback, so the helper cannot be used to redirect real websites.
//! Only the IPv4 address is written: the web servers listen on 127.0.0.1,
//! and an `::1` line would make clients that try IPv6 first get refused
//! (on Windows, after a retry delay of about two seconds).

use std::collections::BTreeSet;

/// Most names one user may map.
pub const MAX_NAMES: usize = 1000;
/// Suffixes the helper accepts.
pub const ALLOWED_SUFFIXES: &[&str] = &[".test", ".localhost"];

const BEGIN: &str = "# BEGIN javal-env";
const END: &str = "# END javal-env";

/// A host name the helper may map: lowercase labels of `a-z`, `0-9` and
/// `-` (not at either end), ending in `.test` or `.localhost`.
pub fn is_allowed_name(name: &str) -> bool {
    if name.len() > 253 || !ALLOWED_SUFFIXES.iter().any(|s| name.ends_with(s)) {
        return false;
    }
    let labels: Vec<&str> = name.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// A Windows SID string (`S-1-5-21-...`), checked so it is safe in a marker.
pub fn is_valid_owner(owner: &str) -> bool {
    owner.len() <= 184
        && owner.starts_with("S-1-")
        && owner[2..].bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HostsError {
    #[error("`{0}` is not a .test or .localhost name")]
    Name(String),
    #[error("at most {MAX_NAMES} names can be mapped")]
    TooMany,
    #[error("invalid owner `{0}`")]
    Owner(String),
}

/// Check and normalise `names` (sorted, no duplicates).
pub fn check_names(names: &[String]) -> Result<Vec<String>, HostsError> {
    if names.len() > MAX_NAMES {
        return Err(HostsError::TooMany);
    }
    let mut out = BTreeSet::new();
    for n in names {
        let n = n.trim().to_ascii_lowercase();
        if !is_allowed_name(&n) {
            return Err(HostsError::Name(n));
        }
        out.insert(n);
    }
    Ok(out.into_iter().collect())
}

fn markers(owner: &str) -> (String, String) {
    (format!("{BEGIN} {owner}"), format!("{END} {owner}"))
}

/// Which lines of `lines` belong to managed blocks (markers included).
/// `is_begin` / `is_end` pick the markers. A BEGIN without a later END
/// covers only its own line, so a damaged block never swallows the rest
/// of the file.
fn block_lines(
    lines: &[&str],
    is_begin: impl Fn(&str) -> bool,
    is_end: impl Fn(&str) -> bool,
) -> Vec<bool> {
    let mut managed = vec![false; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        if is_begin(lines[i].trim()) {
            match (i + 1..lines.len()).find(|&j| is_end(lines[j].trim())) {
                Some(j) => {
                    managed[i..=j].iter_mut().for_each(|m| *m = true);
                    i = j + 1;
                    continue;
                }
                None => managed[i] = true,
            }
        }
        i += 1;
    }
    managed
}

/// `hosts` without the lines `managed` marks, line endings kept.
fn keep_unmanaged(lines: &[&str], managed: &[bool]) -> String {
    lines
        .iter()
        .zip(managed)
        .filter(|(_, m)| !**m)
        .map(|(l, _)| *l)
        .collect()
}

/// The names in `owner`'s block of `hosts`.
pub fn names_of(hosts: &str, owner: &str) -> Vec<String> {
    let (begin, end) = markers(owner);
    let lines: Vec<&str> = hosts.split_inclusive('\n').collect();
    let managed = block_lines(&lines, |t| t == begin, |t| t == end);
    let mut out = BTreeSet::new();
    for (line, m) in lines.iter().zip(&managed) {
        let t = line.trim();
        if *m
            && !t.starts_with('#')
            && let Some(name) = t.split_whitespace().nth(1)
        {
            out.insert(name.to_owned());
        }
    }
    out.into_iter().collect()
}

/// `hosts` with `owner`'s block replaced by `names` (removed when empty).
/// Everything outside the block is kept byte for byte, including the line
/// ending style. `names` must already be checked.
pub fn with_block(hosts: &str, owner: &str, names: &[String]) -> Result<String, HostsError> {
    if !is_valid_owner(owner) {
        return Err(HostsError::Owner(owner.to_owned()));
    }
    let (begin, end) = markers(owner);
    let nl = if hosts.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = hosts.split_inclusive('\n').collect();
    let managed = block_lines(&lines, |t| t == begin, |t| t == end);
    let mut out = keep_unmanaged(&lines, &managed);
    if names.is_empty() {
        return Ok(out);
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(nl);
    }
    out.push_str(&begin);
    out.push_str(nl);
    for n in names {
        out.push_str(&format!("127.0.0.1 {n}{nl}"));
    }
    out.push_str(&end);
    out.push_str(nl);
    Ok(out)
}

/// How many users have a block in `hosts`.
pub fn count_blocks(hosts: &str) -> usize {
    hosts
        .lines()
        .filter(|l| l.trim().starts_with(BEGIN))
        .count()
}

/// `hosts` with every Javal Env block removed (used on uninstall).
pub fn without_any_block(hosts: &str) -> String {
    let lines: Vec<&str> = hosts.split_inclusive('\n').collect();
    let managed = block_lines(&lines, |t| t.starts_with(BEGIN), |t| t.starts_with(END));
    keep_unmanaged(&lines, &managed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "S-1-5-21-1-2-3-1001";
    const YOU: &str = "S-1-5-21-1-2-3-1002";

    fn v(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn names_are_restricted() {
        for ok in ["shop.test", "api.shop.test", "a-b.localhost", "x1.test"] {
            assert!(is_allowed_name(ok), "{ok}");
        }
        for bad in [
            "test",
            ".test",
            "shop..test",
            "-shop.test",
            "shop-.test",
            "Shop.test",
            "google.com",
            "google.com.evil",
            "shop.test.com",
            "sh op.test",
            "shop.test\n127.0.0.1 google.com",
            "localhost",
        ] {
            assert!(!is_allowed_name(bad), "{bad:?}");
        }
        assert_eq!(
            check_names(&v(&["B.test", "a.test", "a.test"])).expect("ok"),
            v(&["a.test", "b.test"])
        );
        assert!(matches!(
            check_names(&v(&["example.com"])),
            Err(HostsError::Name(_))
        ));
        let many: Vec<String> = (0..=MAX_NAMES).map(|i| format!("s{i}.test")).collect();
        assert_eq!(check_names(&many), Err(HostsError::TooMany));
    }

    #[test]
    fn owners_are_sids() {
        assert!(is_valid_owner(ME));
        assert!(!is_valid_owner("S-1-5 x"));
        assert!(!is_valid_owner("javal"));
        assert!(!is_valid_owner("S-1-5-21\n# END"));
    }

    #[test]
    fn blocks_are_replaced_and_isolated() {
        let base = "# system\r\n127.0.0.1 localhost\r\n";
        let a = with_block(base, ME, &v(&["shop.test"])).expect("a");
        assert!(a.starts_with(base), "rest kept");
        assert!(a.contains("127.0.0.1 shop.test\r\n# END"));
        assert!(
            !a.contains("::1"),
            "no IPv6 line: servers listen on 127.0.0.1"
        );
        assert_eq!(names_of(&a, ME), v(&["shop.test"]));

        let b = with_block(&a, YOU, &v(&["blog.test"])).expect("b");
        let c = with_block(&b, ME, &v(&["docs.test", "shop.test"])).expect("c");
        assert_eq!(names_of(&c, ME), v(&["docs.test", "shop.test"]));
        assert_eq!(names_of(&c, YOU), v(&["blog.test"]), "other user kept");
        assert_eq!([base, &a, &c].map(count_blocks), [0, 1, 2]);

        let d = with_block(&c, ME, &[]).expect("d");
        assert!(names_of(&d, ME).is_empty());
        assert_eq!(names_of(&d, YOU), v(&["blog.test"]));
        assert_eq!(without_any_block(&d), base);
        assert_eq!(with_block(base, ME, &[]).expect("noop"), base);
    }

    #[test]
    fn file_without_trailing_newline() {
        let out = with_block("127.0.0.1 localhost", ME, &v(&["a.test"])).expect("ok");
        assert!(out.starts_with("127.0.0.1 localhost\n# BEGIN javal-env "));
        assert!(
            with_block("", ME, &v(&["a.test"]))
                .expect("empty")
                .starts_with("# BEGIN")
        );
    }

    #[test]
    fn a_block_without_end_never_swallows_the_file() {
        let damaged = format!("{BEGIN} {ME}\n127.0.0.1 a.test\n10.0.0.5 intranet\n");
        let out = with_block(&damaged, ME, &v(&["b.test"])).expect("ok");
        assert!(out.contains("10.0.0.5 intranet"), "{out}");
        assert!(out.contains("127.0.0.1 a.test"), "unmarked lines are kept");
        assert_eq!(names_of(&out, ME), v(&["b.test"]));
        let cleaned = without_any_block(&damaged);
        assert_eq!(cleaned, "127.0.0.1 a.test\n10.0.0.5 intranet\n");
        assert!(names_of(&damaged, ME).is_empty());
    }

    #[test]
    fn bad_owner_is_refused() {
        assert!(matches!(
            with_block("", "x\n127.0.0.1 evil.com", &v(&["a.test"])),
            Err(HostsError::Owner(_))
        ));
    }
}
