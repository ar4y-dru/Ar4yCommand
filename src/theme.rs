use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    fmt,
    rc::Rc,
};

use gtk::{gdk, gio, glib, prelude::*};

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SETTINGS_IFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME: &str = "color-scheme";
const GNOME_INTERFACE: &str = "org.gnome.desktop.interface";
const GTK_SCHEME: &str = "gtk-interface-color-scheme";
const GTK_LEGACY_DARK: &str = "gtk-application-prefer-dark-theme";

type PortalSettings = HashMap<String, HashMap<String, glib::Variant>>;

// These indices are stored in settings and backups; append new themes at the end.
pub const APPEARANCES: [&str; 5] = ["Системная", "Мягкая", "Нейтральная", "Киберпанк", "Неон"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextColor([u8; 3]);

impl TextColor {
    pub fn parse(value: &str) -> Option<Self> {
        let hex = value.strip_prefix('#')?;
        if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let [_, red, green, blue] = u32::from_str_radix(hex, 16).ok()?.to_be_bytes();
        Some(Self([red, green, blue]))
    }

    pub fn from_rgba(color: gdk::RGBA) -> Self {
        Self(
            [color.red(), color.green(), color.blue()]
                .map(|channel| (channel * 255.0).round() as u8),
        )
    }

    pub fn rgba(self) -> gdk::RGBA {
        let [red, green, blue] = self.0.map(|channel| f32::from(channel) / 255.0);
        gdk::RGBA::new(red, green, blue, 1.0)
    }
}

impl fmt::Display for TextColor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [red, green, blue] = self.0;
        write!(formatter, "#{red:02X}{green:02X}{blue:02X}")
    }
}

fn appearance_preset(appearance: u32) -> Option<([&'static str; 7], &'static str)> {
    Some(match appearance {
        1 => (
            [
                "#f3f0ed", "#fdfcfb", "#eae6e1", "#22262e", "#cfc8c1", "#225fae", "#e0eafa",
            ],
            "headerbar button:not(.minimize):not(.maximize):not(.close), .action-strip button, entry { border-radius: 10px; }
             headerbar { padding: 5px 8px; }
             .file-list:not(.compact-list) row { min-height: 28px; }",
        ),
        2 => (
            [
                "#eef2f8", "#ffffff", "#e7edf7", "#202a38", "#bfcbe0", "#245a9c", "#e2edfa",
            ],
            "headerbar button:not(.minimize):not(.maximize):not(.close), .action-strip button, entry { border-radius: 5px; }
             .action-key { background-color: #e3ebf7; border-color: #b7c8df; }
             .file-list header button { font-weight: 600; }",
        ),
        3 => (
            [
                "#181a21", "#20232d", "#252936", "#e5e8f0", "#424b5c", "#69d8d0", "#294447",
            ],
            "headerbar button:not(.minimize):not(.maximize):not(.close), .action-strip button, entry { border-radius: 3px; }
             .action-key { color: @ac_accent; border-color: #426d70; }
             .pane-indicator { color: @ac_accent; opacity: 1; }
             progressbar progress { background-color: @ac_accent; border-color: #4aaba4; }
             .destructive-action { color: #f2c66d; }",
        ),
        4 => (
            [
                "#0e1120", "#15192a", "#1b2036", "#dce8ff", "#3c4663", "#49f4dd", "#30294b",
            ],
            include_str!("neon.css"),
        ),
        _ => return None,
    })
}

pub fn appearance_text_color(appearance: u32) -> Option<TextColor> {
    let ([_, _, _, text, ..], _) = appearance_preset(appearance)?;
    TextColor::parse(text)
}

pub fn appearance_css(appearance: u32, text_color: Option<TextColor>) -> String {
    let Some((colors, details)) = appearance_preset(appearance) else {
        return text_color
            .map(|color| {
                format!(
                    "@define-color ac_ui_text {color};\n{}",
                    include_str!("system-text.css")
                )
            })
            .unwrap_or_default();
    };
    let [base, surface, chrome, text, border, accent, selection] = colors;
    let ui_text = text_color.map_or_else(|| "@ac_text".to_owned(), |color| color.to_string());
    format!(
        "@define-color ac_base {base};
         @define-color ac_surface {surface};
         @define-color ac_chrome {chrome};
         @define-color ac_text {text};
         @define-color ac_ui_text {ui_text};
         @define-color ac_border {border};
         @define-color ac_accent {accent};
         @define-color ac_selection {selection};
         {}\n{details}",
        include_str!("appearance.css")
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheme {
    Default,
    Dark,
    Light,
}

struct Theme {
    gtk: gtk::Settings,
    gnome: Option<gio::Settings>,
    portal: RefCell<Option<gio::DBusProxy>>,
    portal_scheme: Cell<Option<Scheme>>,
    revision: Cell<u64>,
}

pub fn follow_system(app: &gtk::Application) {
    let Some(gtk) = gtk::Settings::default() else {
        return;
    };
    let theme = Rc::new(Theme {
        gtk,
        gnome: gnome_settings(),
        portal: RefCell::new(None),
        portal_scheme: Cell::new(None),
        revision: Cell::new(0),
    });
    if let Some(gnome) = &theme.gnome {
        let theme = Rc::downgrade(&theme);
        gnome.connect_changed(Some(COLOR_SCHEME), move |_, _| {
            if let Some(theme) = theme.upgrade() {
                theme.apply();
            }
        });
    }
    theme.apply();

    let weak = Rc::downgrade(&theme);
    app.connect_shutdown(move |_| {
        theme.next_revision();
        theme.portal.borrow_mut().take();
    });
    glib::spawn_future_local(async move {
        let Ok(proxy) = gio::DBusProxy::for_bus_future(
            gio::BusType::Session,
            gio::DBusProxyFlags::DO_NOT_LOAD_PROPERTIES,
            None,
            PORTAL,
            PORTAL_PATH,
            SETTINGS_IFACE,
        )
        .await
        else {
            return;
        };
        if let Some(theme) = weak.upgrade() {
            theme.watch_portal(proxy);
        }
    });
}

impl Theme {
    fn apply(&self) {
        let scheme = self.portal_scheme.get().unwrap_or_else(|| {
            let value = self.gnome.as_ref().map(|gnome| gnome.string(COLOR_SCHEME));
            match value.as_deref() {
                Some("prefer-dark") => Scheme::Dark,
                Some("prefer-light") => Scheme::Light,
                _ => Scheme::Default,
            }
        });
        let dark = match scheme {
            Scheme::Dark => Some(true),
            Scheme::Light => Some(false),
            Scheme::Default => None,
        };

        // Use the new GTK property at runtime without raising the GTK 4.6 build requirement.
        // Never change gtk-theme-name: the system still chooses the actual GTK theme.
        if let Some(property) = self.gtk.find_property(GTK_SCHEME) {
            if let Some(dark) = dark {
                let nick = if dark { "dark" } else { "light" };
                if let Some(value) = glib::EnumClass::with_type(property.value_type())
                    .and_then(|values| values.to_value_by_nick(nick))
                {
                    self.gtk.set_property_from_value(GTK_SCHEME, &value);
                }
            } else {
                self.gtk.reset_property(GTK_SCHEME);
            }
        } else if let Some(dark) = dark {
            self.gtk.set_gtk_application_prefer_dark_theme(dark);
        } else {
            self.gtk.reset_property(GTK_LEGACY_DARK);
        }
    }

    fn watch_portal(self: &Rc<Self>, proxy: gio::DBusProxy) {
        let weak = Rc::downgrade(self);
        proxy.connect_local("g-signal", false, move |args| {
            if args.get(2)?.get::<&str>().ok()? == "SettingChanged" {
                let payload = args.get(3)?.get::<glib::Variant>().ok()?;
                let scheme = changed_scheme(&payload)?;
                let theme = weak.upgrade()?;
                theme.next_revision();
                theme.portal_scheme.set(Some(scheme));
                theme.apply();
            }
            None
        });
        let weak = Rc::downgrade(self);
        proxy.connect_notify_local(Some("g-name-owner"), move |proxy, _| {
            if let Some(theme) = weak.upgrade() {
                theme.read_portal(proxy);
            }
        });
        self.read_portal(&proxy);
        self.portal.replace(Some(proxy));
    }

    fn read_portal(self: &Rc<Self>, proxy: &gio::DBusProxy) {
        let revision = self.next_revision();
        if proxy.g_name_owner().is_none() {
            self.portal_scheme.set(None);
            self.apply();
            return;
        }

        // ReadAll is supported by both versions of the Settings portal.
        let read = proxy.call_future(
            "ReadAll",
            Some(&(vec![APPEARANCE],).to_variant()),
            gio::DBusCallFlags::NONE,
            1500,
        );
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let scheme = read.await.ok().as_ref().and_then(read_scheme);
            // A newer signal or portal restart supersedes an in-flight initial reply.
            if let Some(theme) = weak
                .upgrade()
                .filter(|theme| theme.revision.get() == revision)
            {
                theme.portal_scheme.set(scheme);
                theme.apply();
            }
        });
    }

    fn next_revision(&self) -> u64 {
        let next = self.revision.get().wrapping_add(1);
        self.revision.set(next);
        next
    }
}

fn gnome_settings() -> Option<gio::Settings> {
    let schema = gio::SettingsSchemaSource::default()?.lookup(GNOME_INTERFACE, true)?;
    schema
        .has_key(COLOR_SCHEME)
        .then(|| gio::Settings::new_full(&schema, gio::SettingsBackend::NONE, None))
}

fn scheme(value: &glib::Variant) -> Option<Scheme> {
    match value.get::<u32>()? {
        1 => Some(Scheme::Dark),
        2 => Some(Scheme::Light),
        _ => Some(Scheme::Default),
    }
}

fn read_scheme(payload: &glib::Variant) -> Option<Scheme> {
    if !payload.is::<(PortalSettings,)>() {
        return None;
    }
    let (settings,) = payload.get::<(PortalSettings,)>()?;
    scheme(settings.get(APPEARANCE)?.get(COLOR_SCHEME)?)
}

fn changed_scheme(payload: &glib::Variant) -> Option<Scheme> {
    if !payload.is::<(String, String, glib::Variant)>() {
        return None;
    }
    let (namespace, key, value) = payload.get::<(String, String, glib::Variant)>()?;
    if namespace != APPEARANCE || key != COLOR_SCHEME {
        return None;
    }
    scheme(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_color_accepts_only_opaque_rgb_and_round_trips_through_gtk() {
        let custom = TextColor::parse("#00aBfF").unwrap();
        assert_eq!(custom.to_string(), "#00ABFF");
        assert_eq!(TextColor::from_rgba(custom.rgba()), custom);
        for invalid in ["RGB(0, 0, 0)", "#+12345", "#123456 ", "#abc", "#12345é"] {
            assert_eq!(TextColor::parse(invalid), None);
        }
    }

    #[test]
    fn custom_foreground_does_not_replace_the_theme_palette() {
        let custom = TextColor::parse("#FAB123");
        assert!(appearance_css(0, None).is_empty());
        assert!(!appearance_css(0, custom).contains("ac_surface"));
        assert_eq!(APPEARANCES[4], "Неон");
        let neon = appearance_css(4, custom);
        assert!(neon.contains("@define-color ac_text #dce8ff;"));
        assert!(neon.contains("@define-color ac_ui_text #FAB123;"));
        assert!(neon.contains("@define-color ac_accent #49f4dd;"));
        assert_eq!(appearance_text_color(4), TextColor::parse("#DCE8FF"));
        assert_eq!(appearance_text_color(0), None);
    }

    #[test]
    fn reads_both_explicit_schemes_and_resets_unknown_values() {
        for (value, expected) in [
            (0u32, Scheme::Default),
            (1, Scheme::Dark),
            (2, Scheme::Light),
            (99, Scheme::Default),
        ] {
            let settings = HashMap::from([(
                APPEARANCE,
                HashMap::from([(COLOR_SCHEME, value.to_variant())]),
            )]);
            assert_eq!(read_scheme(&(settings,).to_variant()), Some(expected));
            assert_eq!(
                changed_scheme(&(APPEARANCE, COLOR_SCHEME, value.to_variant()).to_variant()),
                Some(expected)
            );
        }
    }

    #[test]
    fn ignores_unrelated_signals_and_handles_missing_or_wrong_types() {
        let value = 1u32.to_variant();
        assert_eq!(
            changed_scheme(&(APPEARANCE, "contrast", value).to_variant()),
            None
        );
        assert_eq!(
            changed_scheme(&(APPEARANCE, COLOR_SCHEME, 1u32).to_variant()),
            None
        );
        assert_eq!(read_scheme(&(PortalSettings::new(),).to_variant()), None);
        assert_eq!(
            read_scheme(&(HashMap::from([(APPEARANCE, 1u32)]),).to_variant()),
            None
        );
        assert_eq!(scheme(&"dark".to_variant()), None);
    }
}
