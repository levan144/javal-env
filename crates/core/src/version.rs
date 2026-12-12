//! Version strings and matching a request such as `8.3` against installs.

use std::cmp::Ordering;
use std::fmt;
use std::path::Path;

/// A dotted numeric version, e.g. `8.3.14`. Extra text after the numbers
/// (`-rc1`, `+build`) is kept for display but ignored when comparing.
#[derive(Debug, Clone, Eq)]
pub struct Version {
    parts: Vec<u64>,
    raw: String,
}

impl Version {
    /// Parse `8.3.14`, `v22.1.0` or `16`. Returns `None` if it does not
    /// start with a number.
    pub fn parse(s: &str) -> Option<Self> {
        let raw = s.trim();
        let body = raw.strip_prefix(['v', 'V']).unwrap_or(raw);
        let numeric_end = body
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(body.len());
        let parts: Vec<u64> = body[..numeric_end]
            .split('.')
            .filter(|p| !p.is_empty())
            .map(str::parse)
            .collect::<Result<_, _>>()
            .ok()?;
        if parts.is_empty() {
            return None;
        }
        Some(Self {
            parts,
            raw: raw.to_owned(),
        })
    }

    /// Numeric components.
    pub fn parts(&self) -> &[u64] {
        &self.parts
    }

    /// True if every component of `self` equals the start of `other`, so
    /// `8.3` matches `8.3.14` but not `8.30.0`.
    pub fn is_prefix_of(&self, other: &Version) -> bool {
        self.parts.len() <= other.parts.len() && other.parts.starts_with(&self.parts)
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let len = self.parts.len().max(other.parts.len());
        for i in 0..len {
            let a = self.parts.get(i).copied().unwrap_or(0);
            let b = other.parts.get(i).copied().unwrap_or(0);
            match a.cmp(&b) {
                Ordering::Equal => continue,
                ord => return ord,
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// What a project asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VersionRequest {
    /// `latest` or `*`: the highest installed version.
    Latest,
    /// A full or partial version such as `8` or `8.3`.
    Prefix(Version),
}

impl VersionRequest {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "latest" | "*" | "" => Some(Self::Latest),
            other => Version::parse(other).map(Self::Prefix),
        }
    }

    pub fn matches(&self, v: &Version) -> bool {
        match self {
            Self::Latest => true,
            Self::Prefix(p) => p.is_prefix_of(v),
        }
    }
}

/// Pick the highest version from `candidates` that satisfies `request`.
pub fn best_match<'a, I>(request: &VersionRequest, candidates: I) -> Option<Version>
where
    I: IntoIterator<Item = &'a str>,
{
    candidates
        .into_iter()
        .filter_map(Version::parse)
        .filter(|v| request.matches(v))
        .max()
}

/// List installed versions of `tool` (folder names under `versions/<tool>/`).
pub fn installed_versions(versions_dir: &Path, tool: &str) -> std::io::Result<Vec<String>> {
    let dir = versions_dir.join(tool);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            if let Some(name) = entry.file_name().to_str() {
                out.push(name.to_owned());
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).expect("valid version")
    }

    #[test]
    fn parses_common_forms() {
        assert_eq!(v("8.3.14").parts(), &[8, 3, 14]);
        assert_eq!(v("v22.1.0").parts(), &[22, 1, 0]);
        assert_eq!(v("16").parts(), &[16]);
        assert_eq!(v("8.4.0-rc1").parts(), &[8, 4, 0]);
        assert!(Version::parse("lts").is_none());
    }

    #[test]
    fn prefix_matching_is_by_component() {
        assert!(v("8.3").is_prefix_of(&v("8.3.14")));
        assert!(!v("8.3").is_prefix_of(&v("8.30.1")));
        assert!(!v("8.3.14").is_prefix_of(&v("8.3")));
    }

    #[test]
    fn best_match_picks_highest() {
        let installed = ["8.2.27", "8.3.9", "8.3.14", "8.4.1", "junk"];
        let req = VersionRequest::parse("8.3").expect("request");
        assert_eq!(
            best_match(&req, installed).map(|v| v.to_string()),
            Some("8.3.14".into())
        );
        let latest = VersionRequest::parse("latest").expect("request");
        assert_eq!(
            best_match(&latest, installed).map(|v| v.to_string()),
            Some("8.4.1".into())
        );
        let none = VersionRequest::parse("7").expect("request");
        assert!(best_match(&none, installed).is_none());
    }

    #[test]
    fn ordering_treats_missing_parts_as_zero() {
        assert_eq!(v("8.3"), v("8.3.0"));
        assert!(v("8.10") > v("8.9.9"));
    }
}
