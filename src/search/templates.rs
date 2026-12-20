use super::ObjectProperty;

#[derive(Clone, Copy)]
pub enum Filter {
    Files,
    Directories,
    Property(ObjectProperty),
    MinimumSize(u64),
    MaximumSize(u64),
    Recent(&'static str),
}

#[derive(Clone, Copy)]
pub struct Preset {
    pub category: &'static str,
    pub name: &'static str,
    pub masks: &'static str,
    pub filter: Filter,
    pub note: &'static str,
}

impl Preset {
    const fn with_filter(
        category: &'static str,
        name: &'static str,
        filter: Filter,
        note: &'static str,
    ) -> Self {
        Self {
            category,
            name,
            masks: "",
            filter,
            note,
        }
    }

    #[cfg(test)]
    pub fn description(&self) -> String {
        match (self.masks, self.note) {
            ("", note) => note.to_owned(),
            (masks, "") => masks.to_owned(),
            (masks, note) => format!("{masks} · {note}"),
        }
    }

    pub fn display_name(&self) -> &'static str {
        crate::tr!(self.name)
    }

    pub fn display_category(&self) -> &'static str {
        crate::tr!(self.category)
    }

    pub fn display_description(&self) -> String {
        let note = crate::tr!(self.note);
        match (self.masks, note) {
            ("", note) => note.to_owned(),
            (masks, "") => masks.to_owned(),
            (masks, note) => format!("{masks} · {note}"),
        }
    }
}

const MIB: u64 = 1024 * 1024;

// Native equivalents of the PowerUser rules that aren't just lists of masks.
// Keep the single version of the one-hour and directory templates; do not load
// Windows attributes, proprietary plugin conditions or a source search path.
const SPECIAL: &[Preset] = &[
    Preset {
        category: "Видео",
        name: "HDRip-видео",
        masks: "*.avi;*.mkv",
        filter: Filter::MinimumSize(4096 * MIB + 1),
        note: "Больше 4 ГиБ",
    },
    Preset::with_filter(
        "Время",
        "Изменён за последние 5 минут",
        Filter::Recent("5 мин"),
        "По времени изменения",
    ),
    Preset::with_filter(
        "Время",
        "Изменён за последние 10 минут",
        Filter::Recent("10 мин"),
        "По времени изменения",
    ),
    Preset::with_filter(
        "Время",
        "Изменён за последние 20 минут",
        Filter::Recent("20 мин"),
        "По времени изменения",
    ),
    Preset::with_filter(
        "Время",
        "Изменён за последний час",
        Filter::Recent("1 ч"),
        "По времени изменения",
    ),
    Preset::with_filter(
        "Время",
        "Изменён за последний день",
        Filter::Recent("1 д"),
        "По времени изменения",
    ),
    Preset::with_filter("Каталог", "Каталог", Filter::Directories, "Только каталоги"),
    Preset::with_filter(
        "Каталог",
        "Пустой каталог",
        Filter::Property(ObjectProperty::EmptyDirectory),
        "Нет файлов и подкаталогов, включая скрытые",
    ),
    Preset::with_filter(
        "Каталог",
        "Каталог без доступа",
        Filter::Property(ObjectProperty::UnreadableDirectory),
        "Нет прав прочитать содержимое каталога",
    ),
    Preset::with_filter(
        "Размер",
        "Пустой файл",
        Filter::MaximumSize(0),
        "Размер 0 байт",
    ),
    Preset::with_filter(
        "Размер",
        "Файлы меньше 20 МиБ",
        Filter::MaximumSize(20 * MIB - 1),
        "Условие crc<20Mb: только размер, без вычисления CRC",
    ),
    Preset::with_filter(
        "Ссылки",
        "Жёсткая ссылка",
        Filter::Property(ObjectProperty::HardLink),
        "Обычный файл с несколькими жёсткими ссылками",
    ),
    Preset::with_filter(
        "Ссылки",
        "Не символическая ссылка",
        Filter::Property(ObjectProperty::NotSymlink),
        "Исключает символические ссылки Linux",
    ),
    Preset::with_filter(
        "Атрибуты",
        "Скрытые объекты",
        Filter::Property(ObjectProperty::Hidden),
        "Имена, начинающиеся с точки (Linux)",
    ),
];

pub fn catalog() -> Vec<Preset> {
    let mut presets: Vec<_> = include_str!("../../data/poweruser-search-masks.tsv")
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut parts = line.splitn(3, '\t');
            Preset {
                category: parts.next().expect("preset category"),
                name: parts.next().expect("preset name"),
                masks: parts.next().expect("preset masks"),
                filter: Filter::Files,
                note: "",
            }
        })
        .chain(SPECIAL.iter().copied())
        .collect();
    presets.sort_by_key(|preset| preset.category);
    presets
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::search::{Filename, NameMode};

    #[test]
    fn catalogs_all_portable_mask_templates_and_native_filters() {
        let presets = catalog();
        assert_eq!(presets.len(), 103);
        assert_eq!(presets.iter().filter(|p| !p.masks.is_empty()).count(), 90);
        let mut names = HashSet::new();
        for preset in presets {
            assert!(!preset.category.is_empty() && !preset.name.is_empty());
            assert!(names.insert((preset.category, preset.name)));
            assert!(!preset.description().is_empty());
            if !preset.masks.is_empty() {
                assert!(!preset.masks.contains(['/', '\\', '\t']));
                Filename::new(preset.masks, NameMode::Masks, false).unwrap();
            }
        }
    }
}
