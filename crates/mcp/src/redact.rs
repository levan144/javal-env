//! Keeps secrets out of what the AI agent sees and out of the audit log.
//!
//! Two layers: every known secret (the database superuser passwords, read
//! from the daemon) is replaced wherever it appears, and common shapes of a
//! secret are masked even when the value is not known: the password in a
//! URL (`mysql://root:secret@host`) and `password=...` style pairs, as they
//! show up in logs and error messages.

use serde_json::Value;

/// What a hidden value is replaced with.
pub const MASK: &str = "[redacted]";

/// Keys whose value is masked, in text (`password=x`) and in JSON.
const SECRET_KEYS: [&str; 6] = [
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "blowfish_secret",
];

#[derive(Debug, Clone, Default)]
pub struct Redactor {
    secrets: Vec<String>,
}

impl Redactor {
    /// Every known secret is masked by value whatever its length, but only
    /// as a whole token: a password `postgres` hides `:postgres@`, not the
    /// service name `postgresql`.
    pub fn new(secrets: impl IntoIterator<Item = String>) -> Self {
        let mut secrets: Vec<String> = secrets.into_iter().filter(|s| !s.is_empty()).collect();
        // Longest first, so a secret that contains another is masked whole.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Self { secrets }
    }

    /// Mask secrets in free text.
    pub fn text(&self, text: &str) -> String {
        let mut out = text.to_string();
        for s in &self.secrets {
            if out.contains(s.as_str()) {
                out = replace_tokens(&out, s);
            }
        }
        mask_url_passwords(&mask_pairs(&out))
    }

    /// Mask secrets in a JSON value: values under secret-looking keys, and
    /// every string as in [`Redactor::text`].
    pub fn json(&self, v: &Value) -> Value {
        match v {
            Value::String(s) => Value::String(self.text(s)),
            Value::Array(a) => Value::Array(a.iter().map(|x| self.json(x)).collect()),
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, x)| {
                        let x = if is_secret_key(k) && !x.is_null() {
                            Value::String(MASK.into())
                        } else if IDENT_KEYS.contains(&k.as_str()) && x.is_string() {
                            // Names the agent passes back to tools; a user
                            // called like its password stays usable.
                            x.clone()
                        } else {
                            self.json(x)
                        };
                        (k.clone(), x)
                    })
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

/// Keys whose string values are names, never secrets.
const IDENT_KEYS: [&str; 8] = [
    "name", "service", "user", "module", "tool", "database", "domain", "id",
];

/// Replace `secret` in `text` where it stands as a whole token: not right
/// after or before a letter, digit or `_`.
fn replace_tokens(text: &str, secret: &str) -> String {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut prev: Option<char> = None;
    while let Some(i) = rest.find(secret) {
        let before = rest[..i].chars().next_back().or(prev);
        let after = rest[i + secret.len()..].chars().next();
        out.push_str(&rest[..i]);
        if word(before) || word(after) {
            out.push_str(secret);
        } else {
            out.push_str(MASK);
        }
        prev = secret.chars().next_back();
        rest = &rest[i + secret.len()..];
    }
    out.push_str(rest);
    out
}

/// String values under secret-looking keys in `v` (a password the agent
/// passed in, for example).
pub fn secrets_in(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match v {
        Value::Array(a) => a.iter().for_each(|x| out.extend(secrets_in(x))),
        Value::Object(o) => {
            for (k, x) in o {
                match x {
                    Value::String(s) if is_secret_key(k) => out.push(s.clone()),
                    _ => out.extend(secrets_in(x)),
                }
            }
        }
        _ => {}
    }
    out
}

/// `secret` as it appears in a connection URL (percent-encoded like the
/// daemon's `dbauth::url`).
pub fn url_encoded(secret: &str) -> String {
    let mut out = String::new();
    for b in secret.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    SECRET_KEYS
        .iter()
        .any(|s| k == *s || k.ends_with(&format!("_{s}")))
}

/// `scheme://user:pass@host` -> `scheme://user:[redacted]@host`.
fn mask_url_passwords(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // The authority ends at the first `/`, whitespace or quote.
        let end = tail
            .find(|c: char| c == '/' || c.is_whitespace() || c == '"' || c == '\'')
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rfind('@') {
            Some(at) if authority[..at].contains(':') => {
                let colon = authority[..at].find(':').unwrap_or(at);
                out.push_str(&authority[..=colon]);
                out.push_str(MASK);
                out.push_str(&authority[at..]);
            }
            _ => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `password=x`, `password: x`, `"password":"x"`, `--password x` -> masked.
fn mask_pairs(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while search < text.len() {
        // Next key at or after `search`.
        let Some((pos, key)) = SECRET_KEYS
            .iter()
            .filter_map(|k| lower[search..].find(k).map(|p| (search + p, *k)))
            .min_by_key(|(p, k)| (*p, std::cmp::Reverse(k.len())))
        else {
            break;
        };
        let mut i = pos + key.len();
        // Skip a closing quote, then `=`, `:` or spaces (at least one).
        if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
            i += 1;
        }
        let sep_start = i;
        while i < bytes.len() && matches!(bytes[i], b'=' | b':' | b' ' | b'\t') {
            i += 1;
        }
        // `password` alone (a word in a sentence) has no `=` or `:`; a
        // command-line flag (`--password x`) is the one spaced form.
        let sep = &bytes[sep_start..i];
        let flag = pos > 0 && bytes[pos - 1] == b'-' && !sep.is_empty();
        if (!flag && !sep.iter().any(|b| matches!(b, b'=' | b':'))) || sep.len() > 3 {
            search = pos + key.len();
            continue;
        }
        let quote = (i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'')).then(|| bytes[i]);
        let value_start = if quote.is_some() { i + 1 } else { i };
        let mut j = value_start;
        while j < bytes.len() {
            let b = bytes[j];
            let done = match quote {
                Some(q) => b == q,
                None => {
                    b.is_ascii_whitespace() || matches!(b, b'&' | b';' | b',' | b'"' | b'\'' | b')')
                }
            };
            if done {
                break;
            }
            j += 1;
        }
        if j > value_start && !text[value_start..j].starts_with(MASK) {
            out.push_str(&text[copied..value_start]);
            out.push_str(MASK);
            copied = j;
        }
        search = j.max(pos + key.len());
    }
    out.push_str(&text[copied..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn known_secrets_are_masked_anywhere() {
        let r = Redactor::new([
            "q8XkT2mVb7Lp".to_string(),
            "r00t".to_string(),
            String::new(),
        ]);
        assert_eq!(r.text("login q8XkT2mVb7Lp ok"), "login [redacted] ok");
        assert_eq!(
            r.text("IDENTIFIED BY 'r00t'"),
            "IDENTIFIED BY '[redacted]'",
            "short passwords are masked too"
        );
        assert_eq!(
            r.text("plain text"),
            "plain text",
            "an empty secret masks nothing"
        );
    }

    #[test]
    fn helpers() {
        assert_eq!(url_encoded("p@ss!"), "p%40ss%21");
        assert_eq!(
            secrets_in(&json!({"service": "x", "password": "pw1", "a": [{"token": "t"}]})),
            ["t", "pw1"]
        );
    }

    #[test]
    fn url_passwords_are_masked() {
        let r = Redactor::default();
        assert_eq!(
            r.text("url mysql://root:s3cr3t@127.0.0.1:3307/shop end"),
            "url mysql://root:[redacted]@127.0.0.1:3307/shop end"
        );
        assert_eq!(
            r.text("postgresql://postgres@127.0.0.1:5432/"),
            "postgresql://postgres@127.0.0.1:5432/",
            "no password, nothing to hide"
        );
        assert_eq!(r.text("http://shop.test/a:b@c"), "http://shop.test/a:b@c");
    }

    #[test]
    fn password_pairs_are_masked() {
        let r = Redactor::default();
        assert_eq!(
            r.text("password=hunter22 user=x"),
            "password=[redacted] user=x"
        );
        assert_eq!(r.text("DB_PASSWORD=abc123"), "DB_PASSWORD=[redacted]");
        assert_eq!(
            r.text(r#"{"password":"x y"}"#),
            r#"{"password":"[redacted]"}"#
        );
        assert_eq!(r.text("token: abcdef;"), "token: [redacted];");
        assert_eq!(
            r.text("the password was changed"),
            "the password was changed",
            "a word in a sentence is not a pair"
        );
        assert_eq!(r.text("password=[redacted]"), "password=[redacted]");
        assert_eq!(
            r.text("mysqladmin --user root --password hunter22 status"),
            "mysqladmin --user root --password [redacted] status"
        );
        assert_eq!(r.text("-password x"), "-password [redacted]");
    }

    #[test]
    fn json_masks_secret_keys_and_strings() {
        let r = Redactor::new(["topsecretpw".to_string()]);
        let v = json!({
            "user": "root",
            "password": "anything",
            "db_password": null,
            "url": "mysql://root:topsecretpw@127.0.0.1:3307/",
            "lines": ["ok", "IDENTIFIED BY 'topsecretpw'"],
            "port": 3307
        });
        assert_eq!(
            r.json(&v),
            json!({
                "user": "root",
                "password": MASK,
                "db_password": null,
                "url": "mysql://root:[redacted]@127.0.0.1:3307/",
                "lines": ["ok", "IDENTIFIED BY '[redacted]'"],
                "port": 3307
            })
        );
    }
}
