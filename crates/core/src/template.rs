//! Config templates shipped by plugins (`[[services.files]]`).
//!
//! Text is copied as is, except for these tags:
//!
//! ```text
//! {settings.port}            a setting's value as text
//! {settings.name|json}       the value as JSON (quoted and escaped text)
//! {#each settings.users}     repeat the block once per item of a list setting;
//! user {item.name}           inside it, {item.<field>} and {item.<field>|json}
//! {/each}
//! ```
//!
//! A `{#each ...}` or `{/each}` tag followed by a line break drops that line
//! break, so a tag on a line of its own leaves no blank line. Other braces
//! (nginx blocks, JSON), and `{item.x}` outside a loop, are plain text. Path placeholders such as `{state}`
//! are filled in afterwards by the daemon.
//!
//! A template is parsed before it is rendered, so a mistake inside a loop is
//! reported even while the list is empty.

use std::collections::BTreeMap;

use crate::plugin::{SettingDef, SettingKind, SettingValue};

#[derive(Debug, PartialEq, Eq)]
enum Part<'a> {
    Text(&'a str),
    Value {
        scope: Scope,
        key: &'a str,
        json: bool,
    },
    Each {
        key: &'a str,
        body: Vec<Part<'a>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Settings,
    Item,
}

/// Render `text` with the setting values in effect.
pub fn render(
    text: &str,
    defs: &BTreeMap<String, SettingDef>,
    values: &BTreeMap<String, SettingValue>,
) -> Result<String, String> {
    let parts = parse(text, defs)?;
    let mut out = String::with_capacity(text.len());
    write_parts(&parts, values, None, &mut out)?;
    Ok(out)
}

/// Check a template's tags against the setting definitions.
pub fn check(text: &str, defs: &BTreeMap<String, SettingDef>) -> Result<(), String> {
    parse(text, defs).map(|_| ())
}

fn parse<'a>(text: &'a str, defs: &BTreeMap<String, SettingDef>) -> Result<Vec<Part<'a>>, String> {
    let mut stack: Vec<(&'a str, Vec<Part<'a>>)> = Vec::new();
    let mut parts: Vec<Part<'a>> = Vec::new();
    let mut rest = text;
    let line = |at: &str| text[..text.len() - at.len()].matches('\n').count() + 1;
    while let Some(start) = rest.find('{') {
        let tag_text = &rest[start..];
        let Some(tag) = Tag::at(tag_text) else {
            // A brace that starts no tag: keep it and move on.
            parts.push(Part::Text(&rest[..=start]));
            rest = &rest[start + 1..];
            continue;
        };
        if start > 0 {
            parts.push(Part::Text(&rest[..start]));
        }
        let at = line(tag_text);
        let after = &tag_text[tag.len..];
        rest = match tag.kind {
            TagKind::Open(_) | TagKind::Close => skip_line_break(after),
            TagKind::Value { .. } => after,
        };
        match tag.kind {
            TagKind::Value { scope, key, json } => {
                match scope {
                    Scope::Settings => match defs.get(key).map(|d| d.kind) {
                        None => {
                            return Err(format!(
                                "line {at}: `{{settings.{key}}}` names no setting"
                            ));
                        }
                        Some(SettingKind::List) if !json => {
                            return Err(format!(
                                "line {at}: `{{settings.{key}}}` is a list; use \
                                 `{{#each settings.{key}}}` or `{{settings.{key}|json}}`"
                            ));
                        }
                        Some(_) => {}
                    },
                    Scope::Item => {
                        let Some((list, _)) = stack.last() else {
                            // Outside a loop it is plain text (another
                            // tool's own template syntax, say).
                            parts.push(Part::Text(&tag_text[..tag.len]));
                            continue;
                        };
                        if !defs.get(*list).is_some_and(|d| d.fields.contains_key(key)) {
                            return Err(format!(
                                "line {at}: list setting `{list}` has no field `{key}`"
                            ));
                        }
                    }
                }
                parts.push(Part::Value { scope, key, json });
            }
            TagKind::Open(key) => {
                if !stack.is_empty() {
                    return Err(format!("line {at}: {{#each}} blocks cannot be nested"));
                }
                if defs.get(key).map(|d| d.kind) != Some(SettingKind::List) {
                    return Err(format!("line {at}: `{key}` is not a list setting"));
                }
                stack.push((key, std::mem::take(&mut parts)));
            }
            TagKind::Close => {
                let Some((key, outer)) = stack.pop() else {
                    return Err(format!("line {at}: {{/each}} without {{#each}}"));
                };
                let body = std::mem::replace(&mut parts, outer);
                parts.push(Part::Each { key, body });
            }
        }
    }
    if !rest.is_empty() {
        parts.push(Part::Text(rest));
    }
    if let Some((key, _)) = stack.last() {
        return Err(format!(
            "`{{#each settings.{key}}}` is never closed with {{/each}}"
        ));
    }
    Ok(parts)
}

fn skip_line_break(s: &str) -> &str {
    s.strip_prefix("\r\n")
        .or_else(|| s.strip_prefix('\n'))
        .unwrap_or(s)
}

fn write_parts(
    parts: &[Part<'_>],
    values: &BTreeMap<String, SettingValue>,
    item: Option<&BTreeMap<String, SettingValue>>,
    out: &mut String,
) -> Result<(), String> {
    for p in parts {
        match p {
            Part::Text(t) => out.push_str(t),
            Part::Value { scope, key, json } => {
                let v = match scope {
                    Scope::Settings => values.get(*key),
                    Scope::Item => item.and_then(|i| i.get(*key)),
                }
                .ok_or_else(|| format!("no value for `{key}`"))?;
                if *json {
                    out.push_str(&to_json(v).to_string());
                } else {
                    out.push_str(&v.to_string());
                }
            }
            Part::Each { key, body } => {
                if let Some(SettingValue::List(items)) = values.get(*key) {
                    for i in items {
                        write_parts(body, values, Some(i), out)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// A setting value as JSON.
pub fn to_json(v: &SettingValue) -> serde_json::Value {
    match v {
        SettingValue::Bool(b) => serde_json::Value::Bool(*b),
        SettingValue::Int(i) => serde_json::Value::from(*i),
        SettingValue::Str(s) => serde_json::Value::String(s.clone()),
        SettingValue::List(items) => serde_json::Value::Array(
            items
                .iter()
                .map(|i| {
                    serde_json::Value::Object(
                        i.iter().map(|(k, v)| (k.clone(), to_json(v))).collect(),
                    )
                })
                .collect(),
        ),
    }
}

struct Tag<'a> {
    kind: TagKind<'a>,
    len: usize,
}

enum TagKind<'a> {
    Value {
        scope: Scope,
        key: &'a str,
        json: bool,
    },
    Open(&'a str),
    Close,
}

impl<'a> Tag<'a> {
    /// The tag that `s` (starting at `{`) opens, if it is one.
    fn at(s: &'a str) -> Option<Self> {
        let end = s.find('}')?;
        let inner = &s[1..end];
        let len = end + 1;
        if inner == "/each" {
            return Some(Self {
                kind: TagKind::Close,
                len,
            });
        }
        if let Some(key) = inner.strip_prefix("#each settings.") {
            return is_key(key).then_some(Self {
                kind: TagKind::Open(key),
                len,
            });
        }
        let (scope, rest) = if let Some(r) = inner.strip_prefix("settings.") {
            (Scope::Settings, r)
        } else {
            (Scope::Item, inner.strip_prefix("item.")?)
        };
        let (key, json) = match rest.strip_suffix("|json") {
            Some(k) => (k, true),
            None => (rest, false),
        };
        is_key(key).then_some(Self {
            kind: TagKind::Value { scope, key, json },
            len,
        })
    }
}

fn is_key(k: &str) -> bool {
    !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEFS: &str = r#"
[port]
type = "port"
default = 2121

[motd]
type = "string"
default = "say \"hi\""

[users]
type = "list"
default = [{ name = "ann", password = "a&b" }]
unique = "name"

[users.fields.name]
type = "string"
default = ""
required = true

[users.fields.password]
type = "secret"
default = ""

[users.fields.admin]
type = "bool"
default = false
"#;

    fn setup() -> (BTreeMap<String, SettingDef>, BTreeMap<String, SettingValue>) {
        let defs: BTreeMap<String, SettingDef> = toml::from_str(DEFS).expect("defs");
        let values = crate::plugin::resolve_settings(&defs, &BTreeMap::new()).expect("values");
        (defs, values)
    }

    #[test]
    fn list_fields_keep_their_order() {
        let (defs, _) = setup();
        let keys: Vec<&String> = defs["users"].fields.keys().collect();
        assert_eq!(keys, ["name", "password", "admin"]);
        // Also through a whole manifest, which is read as a table first.
        let text = format!(
            "id = \"com.example.ftp\"\nname = \"FTP\"\ntool = \"ftp\"\ncategory = \"other\"\n{}",
            DEFS.replace("\n[", "\n[settings.")
        );
        let m = crate::module::Manifest::parse("ftp.toml", &text).expect("manifest");
        let keys: Vec<&String> = m.settings["users"].fields.keys().collect();
        assert_eq!(keys, ["name", "password", "admin"]);
    }

    #[test]
    fn renders_values_loops_and_json() {
        let (defs, values) = setup();
        let text = "listen 127.0.0.1:{settings.port}\nserver {\n  motd {settings.motd|json}\n}\n\
                    {#each settings.users}\nuser {item.name} {item.password} admin={item.admin}\n{/each}\n\
                    users = {settings.users|json}\n{state}/x\n";
        let out = render(text, &defs, &values).expect("render");
        assert_eq!(
            out,
            "listen 127.0.0.1:2121\nserver {\n  motd \"say \\\"hi\\\"\"\n}\n\
             user ann a&b admin=false\n\
             users = [{\"admin\":false,\"name\":\"ann\",\"password\":\"a&b\"}]\n{state}/x\n"
        );
        let two = BTreeMap::from([(
            "users".to_owned(),
            SettingValue::List(vec![
                BTreeMap::from([("name".to_owned(), SettingValue::Str("x".into()))]),
                BTreeMap::from([("name".to_owned(), SettingValue::Str("y".into()))]),
            ]),
        )]);
        let values = crate::plugin::resolve_settings(&defs, &two).expect("chosen");
        let out = render("{#each settings.users}{item.name},{/each}", &defs, &values).expect("r");
        assert_eq!(out, "x,y,");
        let none = BTreeMap::from([("users".to_owned(), SettingValue::List(Vec::new()))]);
        let values = crate::plugin::resolve_settings(&defs, &none).expect("empty");
        assert_eq!(
            render(
                "a\n{#each settings.users}\n{item.name}\n{/each}\nb",
                &defs,
                &values
            )
            .expect("empty list"),
            "a\nb"
        );
    }

    #[test]
    fn mistakes_are_reported_even_for_empty_lists() {
        let (defs, _) = setup();
        for (bad, why) in [
            ("{settings.nope}", "names no setting"),
            ("{settings.users}", "is a list"),
            (
                "{#each settings.users}{item.nope}{/each}",
                "no field `nope`",
            ),
            ("{#each settings.port}{/each}", "not a list setting"),
            ("{#each settings.users}", "never closed"),
            ("{/each}", "without {#each}"),
            (
                "{#each settings.users}{#each settings.users}{/each}{/each}",
                "nested",
            ),
        ] {
            let e = check(bad, &defs).expect_err(bad);
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(check("server { listen {settings.port}; } {other} {", &defs).is_ok());
        let (_, values) = setup();
        assert_eq!(
            render("id={item.id}", &defs, &values).expect("text"),
            "id={item.id}"
        );
    }
}
