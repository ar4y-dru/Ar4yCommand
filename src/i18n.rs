use serde::Deserialize;
use std::collections::HashMap;
use std::env;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Russian,
    English,
    German,
    Spanish,
    French,
    Ukrainian,
}

impl Language {
    pub const ALL: [Self; 6] = [
        Self::Russian,
        Self::English,
        Self::German,
        Self::Spanish,
        Self::French,
        Self::Ukrainian,
    ];

    pub const fn code(self) -> &'static str {
        match self {
            Self::Russian => "ru",
            Self::English => "en",
            Self::German => "de",
            Self::Spanish => "es",
            Self::French => "fr",
            Self::Ukrainian => "uk",
        }
    }

    pub const fn native_name(self) -> &'static str {
        match self {
            Self::Russian => "Русский",
            Self::English => "English",
            Self::German => "Deutsch",
            Self::Spanish => "Español",
            Self::French => "Français",
            Self::Ukrainian => "Українська",
        }
    }

    pub fn from_code(code: &str) -> Option<Self> {
        match code.trim().to_ascii_lowercase().as_str() {
            "ru" => Some(Self::Russian),
            "en" => Some(Self::English),
            "de" => Some(Self::German),
            "es" => Some(Self::Spanish),
            "fr" => Some(Self::French),
            "uk" => Some(Self::Ukrainian),
            _ => None,
        }
    }

    fn index(self) -> u8 {
        match self {
            Self::Russian => 0,
            Self::English => 1,
            Self::German => 2,
            Self::Spanish => 3,
            Self::French => 4,
            Self::Ukrainian => 5,
        }
    }

    fn from_index(index: u8) -> Self {
        match index {
            1 => Self::English,
            2 => Self::German,
            3 => Self::Spanish,
            4 => Self::French,
            5 => Self::Ukrainian,
            _ => Self::Russian,
        }
    }
}

fn language_from_locale(value: &str) -> Option<Language> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    let without_encoding = value.split('.').next().unwrap_or(value);
    let without_modifier = without_encoding
        .split('@')
        .next()
        .unwrap_or(without_encoding);
    let normalized = without_modifier.replace('-', "_");
    let primary = normalized.split('_').next().unwrap_or_default();
    if primary.eq_ignore_ascii_case("c") || primary.eq_ignore_ascii_case("posix") {
        return None;
    }
    Language::from_code(primary)
}

fn language_from_language_list(value: &str) -> Option<Language> {
    value.split(':').find_map(language_from_locale)
}

fn language_from_env_values(
    language: Option<&str>,
    lc_all: Option<&str>,
    lc_messages: Option<&str>,
    lang: Option<&str>,
) -> Language {
    language
        .and_then(language_from_language_list)
        .or_else(|| lc_all.and_then(language_from_locale))
        .or_else(|| lc_messages.and_then(language_from_locale))
        .or_else(|| lang.and_then(language_from_locale))
        .unwrap_or(Language::Russian)
}

pub fn system_language() -> Language {
    let language = env::var("LANGUAGE").ok();
    let lc_all = env::var("LC_ALL").ok();
    let lc_messages = env::var("LC_MESSAGES").ok();
    let lang = env::var("LANG").ok();
    language_from_env_values(
        language.as_deref(),
        lc_all.as_deref(),
        lc_messages.as_deref(),
        lang.as_deref(),
    )
}

static CURRENT_LANGUAGE: AtomicU8 = AtomicU8::new(0);

#[derive(Deserialize)]
struct TranslationFile {
    en: HashMap<String, String>,
    de: HashMap<String, String>,
    es: HashMap<String, String>,
    fr: HashMap<String, String>,
    uk: HashMap<String, String>,
}

impl TranslationFile {
    fn for_language(&self, language: Language) -> Option<&HashMap<String, String>> {
        match language {
            Language::Russian => None,
            Language::English => Some(&self.en),
            Language::German => Some(&self.de),
            Language::Spanish => Some(&self.es),
            Language::French => Some(&self.fr),
            Language::Ukrainian => Some(&self.uk),
        }
    }
}

fn translations() -> Option<&'static TranslationFile> {
    static TRANSLATIONS: OnceLock<Option<TranslationFile>> = OnceLock::new();
    TRANSLATIONS
        .get_or_init(|| serde_json::from_str(include_str!("i18n/translations.json")).ok())
        .as_ref()
}

pub fn language() -> Language {
    Language::from_index(CURRENT_LANGUAGE.load(Ordering::Relaxed))
}

pub fn set_language(language: Language) {
    CURRENT_LANGUAGE.store(language.index(), Ordering::Relaxed);
}

pub fn translate(text: &'static str) -> &'static str {
    let language = language();
    translations()
        .and_then(|file| file.for_language(language))
        .and_then(|table| table.get(text))
        .map_or(text, String::as_str)
}

#[macro_export]
macro_rules! tr {
    ($text:expr $(,)?) => {
        $crate::i18n::translate($text)
    };
}

#[macro_export]
macro_rules! trf {
    ($template:expr $(,)?) => {{
        let template = $crate::tr!($template);
        formatx::formatx!(template).unwrap_or_else(|_| template.to_owned())
    }};
    ($template:expr, $($args:tt)+) => {{
        let template = $crate::tr!($template);
        formatx::formatx!(template, $($args)+).unwrap_or_else(|_| template.to_owned())
    }};
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::{Path, PathBuf};

    const DYNAMIC_KEYS: &[&str] = &[
        "*caption",
        "ADD",
        "COMMANDS[a].1",
        "COMMANDS[b].1",
        "COMMANDS[index].1",
        "EXPORT",
        "FIELD_LABELS[i]",
        "FIELD_LABELS[index]",
        "IMPORT",
        "LABEL",
        "NAV_HINT",
        "Self::STALE",
        "TITLE",
        "command.title",
        "heading",
        "label",
        "name",
        "p.category",
        "p.name",
        "p.note",
        "self.category",
        "self.name",
        "self.note",
        "settings::BEHAVIOR",
        "title",
    ];

    #[test]
    fn locale_normalization_handles_encodings_modifiers_and_language_lists() {
        assert_eq!(language_from_locale("ru_RU.UTF-8"), Some(Language::Russian));
        assert_eq!(language_from_locale("en-US"), Some(Language::English));
        assert_eq!(language_from_locale("de_DE@euro"), Some(Language::German));
        assert_eq!(
            language_from_locale("uk_UA.UTF-8@euro"),
            Some(Language::Ukrainian)
        );
        assert_eq!(language_from_locale("C.UTF-8"), None);
        assert_eq!(language_from_locale("POSIX"), None);
        assert_eq!(
            language_from_language_list("uk_UA:ru_RU"),
            Some(Language::Ukrainian)
        );
        assert_eq!(
            language_from_language_list("xx_YY:fr_FR"),
            Some(Language::French)
        );
        assert_eq!(language_from_language_list("C:POSIX"), None);
    }

    #[test]
    fn system_language_prefers_language_then_lc_all_then_lc_messages_then_lang() {
        assert_eq!(
            language_from_env_values(Some("uk_UA"), Some("de_DE"), Some("es_ES"), Some("fr_FR")),
            Language::Ukrainian
        );
        assert_eq!(
            language_from_env_values(Some("xx_YY"), Some("de_DE"), Some("es_ES"), Some("fr_FR")),
            Language::German
        );
        assert_eq!(
            language_from_env_values(Some("C"), Some("POSIX"), Some("es_ES"), Some("fr_FR")),
            Language::Spanish
        );
        assert_eq!(
            language_from_env_values(None, None, None, Some("en_GB.UTF-8")),
            Language::English
        );
        assert_eq!(
            language_from_env_values(None, Some("C.UTF-8"), None, Some("POSIX")),
            Language::Russian
        );
    }

    fn placeholder_signature(text: &str) -> Vec<&str> {
        let mut result = Vec::new();
        let bytes = text.as_bytes();
        let mut index = 0;
        while index < bytes.len() {
            if bytes[index] != b'{' {
                index += 1;
                continue;
            }
            if bytes.get(index + 1) == Some(&b'{') {
                index += 2;
                continue;
            }
            if let Some(offset) = bytes[index + 1..].iter().position(|byte| *byte == b'}') {
                let end = index + 1 + offset;
                result.push(&text[index + 1..end]);
                index = end + 1;
            } else {
                break;
            }
        }
        result
    }

    #[test]
    fn translation_tables_have_matching_keys_and_placeholders() {
        let file = translations().expect("translations.json is valid");
        let reference = &file.en;
        assert!(!reference.is_empty());
        for language in [
            Language::English,
            Language::German,
            Language::Spanish,
            Language::French,
            Language::Ukrainian,
        ] {
            let table = file.for_language(language).unwrap();
            assert_eq!(
                table.len(),
                reference.len(),
                "{language:?}: key count mismatch"
            );
            for (key, english) in reference {
                let translated = table
                    .get(key)
                    .unwrap_or_else(|| panic!("{language:?}: missing key {key:?}"));
                assert!(
                    !translated.trim().is_empty(),
                    "{language:?}: empty key {key:?}"
                );
                assert_eq!(
                    placeholder_signature(translated),
                    placeholder_signature(english),
                    "{language:?}: placeholder mismatch for {key:?}"
                );
            }
        }
    }

    fn rust_string_at(source: &str, quote: usize) -> Option<(String, usize)> {
        let bytes = source.as_bytes();
        if bytes.get(quote) != Some(&b'"') {
            return None;
        }
        let mut index = quote + 1;
        let mut value = String::new();
        while index < bytes.len() {
            match bytes[index] {
                b'"' => return Some((value, index + 1)),
                b'\\' => {
                    index += 1;
                    let escaped = *bytes.get(index)?;
                    if escaped == b'\n' || escaped == b'\r' {
                        if escaped == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                            index += 1;
                        }
                        index += 1;
                        while bytes.get(index).is_some_and(u8::is_ascii_whitespace) {
                            index += 1;
                        }
                        continue;
                    }
                    match escaped {
                        b'n' => value.push('\n'),
                        b'r' => value.push('\r'),
                        b't' => value.push('\t'),
                        b'\\' => value.push('\\'),
                        b'"' => value.push('"'),
                        b'\'' => value.push('\''),
                        b'0' => value.push('\0'),
                        b'x' => {
                            let hex = source.get(index + 1..index + 3)?;
                            value.push(char::from(u8::from_str_radix(hex, 16).ok()?));
                            index += 2;
                        }
                        b'u' if bytes.get(index + 1) == Some(&b'{') => {
                            let end = source.get(index + 2..)?.find('}')? + index + 2;
                            let code = u32::from_str_radix(&source[index + 2..end], 16).ok()?;
                            value.push(char::from_u32(code)?);
                            index = end;
                        }
                        other => value.push(char::from(other)),
                    }
                    index += 1;
                }
                _ => {
                    let character = source[index..].chars().next()?;
                    value.push(character);
                    index += character.len_utf8();
                }
            }
        }
        None
    }

    fn dynamic_expression(source: &str, start: usize) -> String {
        let bytes = source.as_bytes();
        let mut index = start;
        let mut depth = 0usize;
        let mut in_string = false;
        let mut escaped = false;
        while index < bytes.len() {
            let byte = bytes[index];
            if in_string {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    in_string = false;
                }
                index += 1;
                continue;
            }
            match byte {
                b'"' => in_string = true,
                b'(' | b'[' | b'{' => depth += 1,
                b')' if depth == 0 => break,
                b')' | b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => break,
                _ => {}
            }
            index += 1;
        }
        source[start..index]
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn collect_rust_files(directory: &Path, result: &mut Vec<PathBuf>) {
        for entry in fs::read_dir(directory).expect("read source directory") {
            let path = entry.expect("read source entry").path();
            if path.is_dir() {
                collect_rust_files(&path, result);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                result.push(path);
            }
        }
    }

    #[test]
    fn translation_keys_used_in_source_are_present() {
        let file = translations().expect("translations.json is valid");
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rust_files(&root, &mut files);
        files.sort();

        let mut missing = Vec::new();
        let mut unexpected_dynamic = Vec::new();
        for path in files {
            if path.file_name().is_some_and(|name| name == "i18n.rs") {
                continue;
            }
            let source = fs::read_to_string(&path).expect("read Rust source");
            for pattern in ["tr!(", "trf!("] {
                for (position, _) in source.match_indices(pattern) {
                    if source[..position]
                        .chars()
                        .next_back()
                        .is_some_and(|character| character.is_alphanumeric() || character == '_')
                    {
                        continue;
                    }
                    let mut argument = position + pattern.len();
                    let remaining = &source[argument..];
                    let whitespace = remaining
                        .chars()
                        .take_while(|character| character.is_whitespace())
                        .map(char::len_utf8)
                        .sum::<usize>();
                    argument += whitespace;
                    if source.as_bytes().get(argument) == Some(&b'"') {
                        let (key, _) = rust_string_at(&source, argument)
                            .unwrap_or_else(|| panic!("unterminated string in {}", path.display()));
                        if !file.en.contains_key(&key) {
                            missing.push(format!("{}: {key:?}", path.display()));
                        }
                    } else {
                        let expression = dynamic_expression(&source, argument);
                        if !DYNAMIC_KEYS.contains(&expression.as_str()) {
                            unexpected_dynamic.push(format!("{}: {expression:?}", path.display()));
                        }
                    }
                }
            }
        }

        assert!(
            missing.is_empty(),
            "translation keys missing from translations.json:\n{}",
            missing.join("\n")
        );
        assert!(
            unexpected_dynamic.is_empty(),
            "dynamic translation expressions need an audit allowlist entry:\n{}",
            unexpected_dynamic.join("\n")
        );
        assert!(file.en.contains_key("Миниатюры изображений"));
    }
}
