//! A bounded reader for local HTML, not a browser. Only text, style ranges,
//! anchors and explicit link targets reach GTK. No document markup is passed
//! to Pango, a web engine, a shell or a network client.
use regex::Regex;
use std::{collections::HashMap, sync::LazyLock};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Style {
    Heading,
    Subheading,
    Bold,
    Italic,
    Code,
    Link,
}

pub(super) struct Link {
    pub start: i32,
    pub end: i32,
    pub target: String,
}

#[derive(Default)]
pub(super) struct Page {
    pub text: String,
    pub spans: Vec<(Style, i32, i32)>,
    pub links: Vec<Link>,
    pub anchors: HashMap<String, i32>,
    pub truncated: bool,
}

impl Page {
    pub fn link_at(&self, offset: i32) -> Option<&Link> {
        self.links
            .iter()
            .find(|link| (link.start..link.end).contains(&offset))
    }
}

fn decode(value: &str) -> String {
    static ENTITY: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"&(#(?:[xX][\da-fA-F]+|\d+)|[a-zA-Z]+);").unwrap());
    ENTITY
        .replace_all(value, |captures: &regex::Captures<'_>| {
            let key = &captures[1];
            let character = match key {
                "amp" | "AMP" => Some('&'),
                "lt" | "LT" => Some('<'),
                "gt" | "GT" => Some('>'),
                "quot" | "QUOT" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some(' '),
                "mdash" => Some('—'),
                "ndash" => Some('–'),
                "copy" => Some('©'),
                "hellip" => Some('…'),
                "laquo" => Some('«'),
                "raquo" => Some('»'),
                _ if key.starts_with("#x") || key.starts_with("#X") => {
                    u32::from_str_radix(&key[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if key.starts_with('#') => key[1..].parse().ok().and_then(char::from_u32),
                _ => None,
            };
            character
                .filter(|c| !c.is_control())
                .map(|c| c.to_string())
                .unwrap_or_else(|| captures[0].to_owned())
        })
        .into_owned()
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    static ATTRIBUTE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)\s([a-z][\w:-]*)\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#).unwrap()
    });
    ATTRIBUTE.captures_iter(tag).find_map(|matches| {
        if !matches[1].eq_ignore_ascii_case(name) {
            return None;
        }
        let value = matches
            .get(2)
            .or_else(|| matches.get(3))
            .or_else(|| matches.get(4))?
            .as_str();
        (value.len() <= 4096).then(|| decode(value))
    })
}

#[derive(Default)]
struct Reader {
    page: Page,
    offset: i32,
    open: Vec<(String, Style, i32, Option<String>)>,
    space: bool,
    pre: bool,
}

impl Reader {
    fn append(&mut self, value: &str) {
        self.page.text.push_str(value);
        self.offset += value.chars().count() as i32;
    }

    fn text(&mut self, raw: &str) {
        let value = decode(raw);
        if self.pre {
            self.append(&value);
            return;
        }
        for c in value.chars() {
            if c.is_whitespace() {
                self.space = !self.page.text.is_empty() && !self.page.text.ends_with('\n');
                continue;
            }
            if self.space {
                self.append(" ");
                self.space = false;
            }
            self.page.text.push(c);
            self.offset += 1;
        }
    }

    fn newline(&mut self, blank: bool) {
        self.space = false;
        if self.page.text.is_empty() {
            return;
        }
        if !self.page.text.ends_with('\n') {
            self.append("\n");
        }
        if blank && !self.page.text.ends_with("\n\n") {
            self.append("\n");
        }
    }

    fn finish(&mut self, index: usize) {
        let (_, style, start, target) = self.open.remove(index);
        if start >= self.offset {
            return;
        }
        self.page.spans.push((style, start, self.offset));
        if let Some(target) = target {
            self.page.links.push(Link {
                start,
                end: self.offset,
                target,
            });
        }
    }

    fn tag(&mut self, name: &str, tag: &str, closing: bool) {
        use Style::*;
        if closing {
            if let Some(index) = self.open.iter().rposition(|(open, ..)| open == name) {
                self.finish(index);
            }
        }
        match name {
            "pre" => {
                self.pre = !closing;
                self.newline(true);
            }
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "blockquote" | "section"
            | "article" => self.newline(true),
            "br" | "div" | "ul" | "ol" | "tr" | "hr" | "header" | "footer" => self.newline(false),
            "li" if !closing => {
                self.newline(false);
                self.append("•  ");
            }
            "td" | "th" if closing => self.append("\t"),
            _ => {}
        }
        if closing {
            return;
        }
        if self.page.anchors.len() < 1024
            && let Some(id) = attribute(tag, "id")
                .or_else(|| (name == "a").then(|| attribute(tag, "name")).flatten())
        {
            self.page.anchors.entry(id).or_insert(self.offset);
        }
        if name == "img"
            && let Some(alt) = attribute(tag, "alt")
        {
            self.text(&alt);
        }
        let target = if name == "a" && self.page.links.len() < 512 {
            attribute(tag, "href").filter(|s| !s.is_empty())
        } else {
            None
        };
        let style = match name {
            "h1" => Heading,
            "h2" | "h3" | "h4" | "h5" | "h6" => Subheading,
            "strong" | "b" | "th" => Bold,
            "em" | "i" | "blockquote" => Italic,
            "pre" | "code" | "kbd" => Code,
            "a" if target.is_some() => Link,
            _ => return,
        };
        if self.open.len() < 64 {
            self.open
                .push((name.to_owned(), style, self.offset, target));
        }
    }
}

pub(super) fn parse(text: &str) -> Page {
    // Byte positions in the ASCII-folded text also index the UTF-8 original.
    let folded = text.to_ascii_lowercase();
    let mut reader = Reader::default();
    let mut cursor = 0;
    let mut tags = 0;
    while cursor < text.len() {
        let Some(start) = text[cursor..].find('<').map(|n| n + cursor) else {
            reader.text(&text[cursor..]);
            break;
        };
        reader.text(&text[cursor..start]);
        if folded[start..].starts_with("<!--") {
            let Some(end) = folded[start + 4..].find("-->") else {
                break;
            };
            cursor = start + 4 + end + 3;
            continue;
        }
        if !folded
            .as_bytes()
            .get(start + 1)
            .is_some_and(|c| c.is_ascii_alphabetic() || b"!?/".contains(c))
        {
            reader.text("<");
            cursor = start + 1;
            continue;
        }
        let mut quoted = None;
        let end = text[start..].char_indices().find_map(|(pos, c)| {
            if quoted == Some(c) {
                quoted = None;
            } else if quoted.is_none() {
                if matches!(c, '"' | '\'') {
                    quoted = Some(c);
                }
                if c == '>' {
                    return Some(start + pos);
                }
            }
            None
        });
        let Some(end) = end else { break };
        tags += 1;
        if tags > 8192 {
            reader.page.truncated = true;
            break;
        }
        let tag = &text[start + 1..end];
        let closing = tag.starts_with('/');
        let name = folded[start + 1..end]
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        cursor = end + 1;
        if !closing
            && matches!(
                name,
                "head" | "script" | "style" | "template" | "iframe" | "object" | "svg"
            )
        {
            let Some(skip) = folded[cursor..].find(&format!("</{name}")) else {
                break;
            };
            cursor += skip;
            continue;
        }
        reader.tag(name, tag, closing);
    }
    while !reader.open.is_empty() {
        reader.finish(reader.open.len() - 1);
    }
    reader.page.links.sort_by_key(|link| link.start);
    reader.page
}
