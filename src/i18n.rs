use serde::Deserialize;
use std::collections::HashMap;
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

    pub fn from_code(code: &str) -> Self {
        match code.trim().to_ascii_lowercase().as_str() {
            "en" => Self::English,
            "de" => Self::German,
            "es" => Self::Spanish,
            "fr" => Self::French,
            "uk" => Self::Ukrainian,
            _ => Self::Russian,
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
