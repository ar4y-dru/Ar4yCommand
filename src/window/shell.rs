use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    io,
    rc::Rc,
};

use gtk::{gio, glib, pango, prelude::*};

use super::{
    Commander, NAV_HINT, copy_queue, file_menu, network_credentials, operations, preferences, rail,
    recovery, shortcuts, system_actions, terminal, workspaces,
};
use crate::{
    locations::{Location, Place},
    panel::Panel,
};

pub async fn build(app: &gtk::Application) {
    let loading = gio::spawn_blocking(|| {
        let (store, mut queue) = copy_queue::Store::open()?;
        let restore_warning = store.restore_active(&mut queue).err().map(|error| {
            crate::trf!(
                "Не удалось восстановить очередь: {error}. Очередь остаётся на паузе.",
                error = error
            )
        });
        let (notes, warning) =
            recovery::read_notes(&store.recovery(), store.active_id().as_deref());
        let warning = restore_warning.or(warning);
        Ok::<_, io::Error>((store, queue, notes, warning))
    });
    let panes = [
        Panel::new(crate::tr!("Левая панель")),
        Panel::new(crate::tr!("Правая панель")),
    ];
    let loaded = loading.await.unwrap_or_else(|_| {
        Err(io::Error::other(crate::tr!(
            "Сбой фонового чтения очереди."
        )))
    });
    let (queue_store, queue, recovery_notes, queue_warning) = match loaded {
        Ok((store, queue, notes, warning)) => {
            (Some(copy_queue::Disk::new(store)), queue, notes, warning)
        }
        Err(error) => (
            None,
            VecDeque::new(),
            Vec::new(),
            Some(crate::trf!(
                "Не удалось открыть очередь и журнал восстановления: {error}. Задания доступны только в этом окне.",
                error = error
            )),
        ),
    };
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("ar4yCommander")
        .default_width(1120)
        .default_height(680)
        .build();
    window.set_size_request(680, 340);
    let header = gtk::HeaderBar::new();
    let brand = gtk::Label::new(Some("ar4yCommander"));
    brand.add_css_class("title");
    header.set_title_widget(Some(&brand));
    let refresh = gtk::Button::from_icon_name("view-refresh-symbolic");
    refresh.set_tooltip_text(Some(crate::tr!("Обновить обе панели (Ctrl+R)")));
    refresh.update_property(&[gtk::accessible::Property::Label(crate::tr!(
        "Обновить обе панели"
    ))]);
    let hidden = gtk::ToggleButton::with_label(crate::tr!("Скрытые файлы"));
    hidden.set_tooltip_text(Some(crate::tr!(
        "Показать или скрыть файлы с точкой в начале имени (Ctrl+H)"
    )));
    header.pack_start(&refresh);
    header.pack_end(&hidden);

    let home = glib::home_dir();
    let destinations = Place::ALL.map(|place| place.location(&home));
    let rail = rail::Rail::new(window.upcast_ref());
    let right = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    right.append(&rail.root);
    panes[1].root.set_hexpand(true);
    right.append(&panes[1].root);
    let split = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .wide_handle(true)
        .vexpand(true)
        .start_child(&panes[0].root)
        .end_child(&right)
        .resize_start_child(true)
        .resize_end_child(true)
        .build();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
    // Give the two file views equal space, independently of their labels and the rail.
    let rail_ref = rail.root.downgrade();
    split.add_tick_callback(move |split, _| {
        let Some(rail) = rail_ref.upgrade() else {
            return glib::ControlFlow::Break;
        };
        if split.width() <= 0 || (rail.is_visible() && rail.width() <= 0) {
            return glib::ControlFlow::Continue;
        }
        if !split.is_position_set() {
            let rail_width = if rail.is_visible() { rail.width() } else { 0 };
            split.set_position((split.width() - rail_width) / 2);
        }
        glib::ControlFlow::Break
    });
    content.append(&split);

    let strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    strip.set_homogeneous(true);
    strip.add_css_class("action-strip");
    let actions: Vec<_> = shortcuts::COMMANDS
        .iter()
        .filter_map(|&(_, title, (key, mods), action)| {
            action.map(|action| {
                (
                    action,
                    action_button(&gtk::accelerator_get_label(key, mods), crate::tr!(title)),
                )
            })
        })
        .collect();
    for (_, button) in &actions {
        strip.append(button);
    }
    content.append(&strip);
    let status = gtk::Label::new(Some(crate::tr!(NAV_HINT)));
    status.set_xalign(0.0);
    status.set_ellipsize(pango::EllipsizeMode::End);
    status.add_css_class("app-status");
    status.set_hexpand(true);
    let progress = gtk::ProgressBar::new();
    progress.set_show_text(true);
    progress.set_hexpand(true);
    progress.set_visible(false);
    let cancel = gtk::Button::with_label(crate::tr!("Отменить"));
    cancel.set_visible(false);
    let current_copy = gtk::Label::new(None);
    current_copy.set_xalign(0.0);
    current_copy.set_ellipsize(pango::EllipsizeMode::Middle);
    current_copy.set_visible(false);
    let queue_button = gtk::MenuButton::builder().visible(false).build();
    let pause = gtk::Button::with_label(crate::tr!("Пауза"));
    pause.set_visible(false);
    let queue_rows = gtk::Box::new(gtk::Orientation::Vertical, 6);
    queue_rows.set_margin_top(8);
    queue_rows.set_margin_bottom(8);
    queue_rows.set_margin_start(10);
    queue_rows.set_margin_end(10);
    let queue_scroll = gtk::ScrolledWindow::builder()
        .min_content_width(300)
        .max_content_height(240)
        .propagate_natural_height(true)
        .child(&queue_rows)
        .build();
    let queue_popover = gtk::Popover::builder().child(&queue_scroll).build();
    queue_button.set_popover(Some(&queue_popover));
    let transfer_bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    transfer_bar.append(&progress);
    let (transfer_menu, rate_limit, power_after) = operations::transfer_options();
    transfer_bar.append(&transfer_menu);
    transfer_bar.append(&queue_button);
    transfer_bar.append(&pause);
    transfer_bar.append(&cancel);
    let operation = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let file_progress = gtk::ProgressBar::builder()
        .show_text(true)
        .visible(false)
        .build();
    operation.set_margin_start(10);
    operation.set_margin_end(10);
    operation.append(&current_copy);
    operation.append(&file_progress);
    operation.append(&transfer_bar);
    content.append(&operation);
    let terminal = terminal::Panel::new();
    content.append(&terminal.root);
    let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    footer.append(&status);
    content.append(&footer);
    let preferences = preferences::Preferences::new(&content, &split, &strip, &panes);
    let workspaces = workspaces::Controls::new(&preferences.settings);
    let bindings = RefCell::new(shortcuts::load(&preferences.settings));
    preferences.restore_layout(&window, &panes);
    let viewer = super::viewer::Panel::new(&window, &header, &content);

    let restored = queue.len();
    let queue_paused = restored != 0
        || queue_store
            .as_ref()
            .is_some_and(copy_queue::Disk::has_active);
    let state = Rc::new(Commander {
        window: window.downgrade(),
        panes,
        actions,
        bindings,
        rail,
        destinations,
        status,
        progress,
        current_copy,
        file_progress,
        transfer_menu,
        rate_limit,
        power_after,
        queue_button,
        queue_rows,
        pause,
        cancel,
        active: Cell::new(0),
        hidden,
        refresh,
        busy: Cell::new(false),
        copying: Cell::new(false),
        paused: Cell::new(queue_paused),
        active_copy: RefCell::new(None),
        copy_queue: RefCell::new(queue),
        queue_store,
        queue_transactions: Default::default(),
        confirmed_close: Cell::new(false),
        copy_policy: Default::default(),
        job_history: RefCell::new(VecDeque::new()),
        recovery_notes: RefCell::new(recovery_notes),
        recovery_warning: RefCell::new(queue_warning.clone()),
        preferences,
        network_credentials: Rc::new(network_credentials::Manager::default()),
        workspaces,
        system_actions: Default::default(),
        clipboard_transfer: RefCell::new(None),
        shelf: Default::default(),
        terminal,
        viewer,
        operation_history: Default::default(),
        directory_watches: Default::default(),
        reveal: Default::default(),
        wfx: Default::default(),
        loading_wfx: Default::default(),
        home,
    });
    workspaces::connect(&state, &window);
    super::viewer::connect(&state);
    let file_menu = file_menu::build(&state, &window);
    style_menu(&file_menu);
    header.pack_start(&file_menu);
    header.pack_start(&preferences::appearance_button(&state, &window));
    let preferences_menu = preferences::menu(&state, &window);
    style_menu(&preferences_menu);
    header.pack_start(&preferences_menu);
    header.pack_end(&system_actions::menu(&state, &window));
    state.connect(&window);
    state.update_queue();
    if let Some(warning) = queue_warning {
        state.set_status(&warning);
    } else if state.has_recovery() {
        state.set_status(crate::tr!("В журнале операций есть записи для проверки."));
    } else if restored != 0 {
        state.set_status(&crate::trf!(
            "Сохранённые задания: {restored}. Нажмите «Продолжить», чтобы запустить очередь.",
            restored = restored
        ));
    }
    shortcuts::refresh(&state);
    preferences::connect(&state);
    let initial = std::env::current_dir().unwrap_or_else(|_| state.home.clone());
    let [left, right] = state
        .preferences
        .start_directories([initial, state.home.clone()]);
    state.load(0, Location::Local(left));
    state.load(1, Location::Local(right));
    window.present();
    state.focus_pane(0);
    system_actions::check_updates(&state);
}

pub(super) fn style_menu(button: &gtk::MenuButton) {
    if let Some(popover) = button.popover() {
        popover.set_has_arrow(false);
        popover.add_css_class("window-menu");
    }
}

fn action_button(key: &str, caption: &str) -> gtk::Button {
    let keycap = gtk::Label::new(Some(key));
    keycap.add_css_class("action-key");
    keycap.set_ellipsize(pango::EllipsizeMode::End);
    keycap.set_max_width_chars(12);
    let contents = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    contents.set_halign(gtk::Align::Center);
    contents.append(&keycap);
    let label = gtk::Label::new(Some(caption));
    label.set_ellipsize(pango::EllipsizeMode::End);
    contents.append(&label);
    let button = gtk::Button::builder().child(&contents).build();
    button.set_tooltip_text(Some(&format!("{caption} ({key})")));
    button.update_property(&[gtk::accessible::Property::Label(&format!(
        "{caption} ({key})"
    ))]);
    button
}
