use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use gtk::{gdk, gio, glib, pango, prelude::*};

use crate::locations::{Entry, Kind, Listing, Location, RemoteUri, WfxLocation};

pub struct Panel {
    pub name: &'static str,
    pub root: gtk::Box,
    pub bar: gtk::Box,
    pub title_bar: gtk::Box,
    pub path_bar: gtk::Box,
    pub options_nav: gtk::Box,
    pub address: gtk::Entry,
    pub up: gtk::Button,
    pub view: gtk::ColumnView,
    detail_columns: [gtk::ColumnViewColumn; 2],
    pub selection: gtk::MultiSelection,
    cursor: Rc<RowCursor>,
    mouse: Rc<MouseSelection>,
    name_cells: NameCells,
    pub location: RefCell<Option<Location>>,
    pub pending: RefCell<Option<glib::JoinHandle<()>>>,
    pub request: Cell<u64>,
    pub navigation_request: Cell<u64>,
    pub loading: Cell<bool>,
    pub applying_listing: Cell<bool>,
    store: gio::ListStore,
    rows: RefCell<Vec<StoredRow>>,
    filtered: gtk::FilterListModel,
    show_parent: Cell<bool>,
    scroller: gtk::ScrolledWindow,
    filter_bar: gtk::Box,
    filter_entry: gtk::SearchEntry,
    filter_query: Rc<RefCell<String>>,
    completion_dirty: Cell<bool>,
    info: gtk::Label,
    indicator: gtk::Label,
}

enum Row {
    Parent,
    File(Rc<Entry>, String),
}

impl Row {
    fn entry(&self) -> Option<&Entry> {
        match self {
            Self::Parent => None,
            Self::File(entry, _) => Some(entry),
        }
    }

    fn is_parent(object: &glib::Object) -> bool {
        object
            .downcast_ref::<glib::BoxedAnyObject>()
            .is_some_and(|object| matches!(*object.borrow::<Self>(), Self::Parent))
    }
}

#[derive(Clone)]
struct StoredRow {
    entry: Rc<Entry>,
    object: glib::BoxedAnyObject,
}

impl StoredRow {
    fn new(entry: Entry) -> Self {
        let entry = Rc::new(entry);
        let object = glib::BoxedAnyObject::new(Row::File(entry.clone(), entry.name.to_lowercase()));
        Self { entry, object }
    }
}

struct RowEdit {
    old: Range<usize>,
    new: Range<usize>,
}

// Keep unchanged runs between sparse edits in the model. If practically the
// whole listing changed, cap signal emissions and splice the middle just once.
const MAX_ROW_EDITS: usize = 16;

fn row_edits(
    old_len: usize,
    new_len: usize,
    retained: impl Iterator<Item = (usize, usize)>,
) -> Vec<RowEdit> {
    let mut edits = Vec::new();
    let (mut old_start, mut new_start) = (0, 0);
    for (old, new) in retained.chain(std::iter::once((old_len, new_len))) {
        if old_start != old || new_start != new {
            if edits.len() == MAX_ROW_EDITS {
                return vec![RowEdit {
                    old: 0..old_len,
                    new: 0..new_len,
                }];
            }
            edits.push(RowEdit {
                old: old_start..old,
                new: new_start..new,
            });
        }
        (old_start, new_start) = (old + 1, new + 1);
    }
    edits
}

// A refresh compares rows within the same location, so an archive member's
// path is sufficient to identify it within that archive index.
#[derive(Eq, PartialEq, Hash)]
enum RowPath<'a> {
    Local(&'a Path),
    Remote(&'a RemoteUri),
    Archive(&'a Path),
    Wfx(&'a WfxLocation),
}

fn row_path(entry: &Entry) -> Option<RowPath<'_>> {
    match &entry.location {
        Location::Local(path) => Some(RowPath::Local(path)),
        Location::Remote(uri) => Some(RowPath::Remote(uri)),
        Location::Archive(_, path) => Some(RowPath::Archive(path)),
        Location::Wfx(location) => Some(RowPath::Wfx(location)),
        Location::Results(_) => None,
    }
}

fn indices(bits: &gtk::Bitset) -> impl Iterator<Item = u32> + '_ {
    gtk::BitsetIter::init_first(bits)
        .into_iter()
        .flat_map(|(rest, first)| std::iter::once(first).chain(rest))
}

#[derive(Default)]
struct RowCursor {
    position: Cell<Option<u32>>,
}

impl RowCursor {
    fn get(&self) -> Option<u32> {
        self.position.get()
    }

    fn set(&self, position: Option<u32>) {
        self.position.set(position);
    }
}

#[derive(Default)]
struct MouseSelection {
    right: Cell<bool>,
    icon: Cell<bool>,
    touch_only: Cell<bool>,
    context: RefCell<Option<ContextHandler>>,
    marked: RefCell<std::collections::BTreeSet<u32>>,
    insert_mode: Cell<bool>,
    parent_navigation: Cell<Option<Instant>>,
}

type ContextHandler = Box<dyn Fn(Option<u32>, &gtk::Widget, f64, f64)>;

#[derive(Clone)]
struct NameCells {
    bound: Rc<RefCell<HashMap<glib::BoxedAnyObject, glib::WeakRef<gtk::Box>>>>,
    items: Rc<RefCell<HashMap<glib::BoxedAnyObject, glib::WeakRef<gtk::ListItem>>>>,
    compact: Rc<Cell<bool>>,
    thumbnails: Rc<Cell<bool>>,
}

impl Default for NameCells {
    fn default() -> Self {
        Self {
            bound: Rc::new(RefCell::new(HashMap::new())),
            items: Rc::new(RefCell::new(HashMap::new())),
            compact: Rc::new(Cell::new(false)),
            thumbnails: Rc::new(Cell::new(true)),
        }
    }
}

impl NameCells {
    fn apply_compact(&self, compact: bool) {
        self.compact.set(compact);
        let thumbnails = self.thumbnails.get();
        for cell in self
            .bound
            .borrow()
            .values()
            .filter_map(glib::WeakRef::upgrade)
        {
            set_row_thumbnail_mode(&cell, compact, thumbnails);
        }
    }

    fn apply_thumbnails(&self, thumbnails: bool) {
        self.thumbnails.set(thumbnails);
        let compact = self.compact.get();
        let rows: Vec<_> = self
            .bound
            .borrow()
            .iter()
            .filter_map(|(object, cell)| cell.upgrade().map(|cell| (object.clone(), cell)))
            .collect();
        for (object, cell) in rows {
            set_row_thumbnail_mode(&cell, compact, thumbnails);
            if !thumbnails || cell.has_css_class("has-thumbnail") {
                continue;
            }
            let item = self
                .items
                .borrow()
                .get(&object)
                .and_then(glib::WeakRef::upgrade);
            if let Some(item) = item {
                if item.item().is_some_and(|current| current == object) {
                    request_row_thumbnail(&item, &object, &cell, self);
                }
            }
        }
    }
}

type ThumbnailKey = (PathBuf, crate::files::FileIdentity);

thread_local! {
    static THUMBNAIL_CACHE: RefCell<HashMap<ThumbnailKey, Option<gdk::Texture>>> =
        RefCell::new(HashMap::new());
}

impl Panel {
    pub fn new(name: &'static str) -> Self {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("file-pane");
        let bar = gtk::Box::new(gtk::Orientation::Vertical, 7);
        bar.add_css_class("pane-bar");
        let bar_title = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let title = gtk::Label::new(Some(name));
        title.set_hexpand(true);
        title.set_xalign(0.0);
        title.add_css_class("pane-title");
        let indicator = gtk::Label::new(Some(crate::tr!("Активная")));
        indicator.add_css_class("pane-indicator");
        indicator.set_visible(false);
        bar_title.append(&title);
        bar_title.append(&indicator);
        bar.append(&bar_title);

        let path_bar = gtk::Box::new(gtk::Orientation::Vertical, 7);
        let nav = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let up = icon_button("go-up-symbolic", crate::tr!("На уровень выше (Alt+↑)"));
        let address = gtk::Entry::builder()
            .hexpand(true)
            .width_chars(12)
            .placeholder_text(crate::tr!("Путь к каталогу"))
            .build();
        address.set_tooltip_text(Some(crate::tr!("Путь к каталогу (Ctrl+L)")));
        address.add_css_class("pane-path");
        nav.append(&up);
        nav.append(&address);
        path_bar.append(&nav);
        let options_nav = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        options_nav.set_visible(false);
        path_bar.append(&options_nav);
        bar.append(&path_bar);
        root.append(&bar);

        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        let filter_query = Rc::new(RefCell::new(String::new()));
        let query = filter_query.clone();
        let filter = gtk::CustomFilter::new(move |item| {
            item.downcast_ref::<glib::BoxedAnyObject>()
                .is_some_and(|item| match &*item.borrow::<Row>() {
                    Row::Parent => true,
                    Row::File(_, name) => name.contains(query.borrow().as_str()),
                })
        });
        let filtered = gtk::FilterListModel::new(Some(store.clone()), None::<gtk::Filter>);
        let selection = gtk::MultiSelection::new(Some(filtered.clone()));
        let cursor = Rc::new(RowCursor::default());
        let cursor_on_selection = cursor.clone();
        selection.connect_selection_changed(move |selection, first, count| {
            // GTK's bulk/range selection can bypass ListItem::selectable.
            if first == 0
                && selection.is_selected(0)
                && selection.item(0).as_ref().is_some_and(Row::is_parent)
            {
                selection.unselect_item(0);
            }
            if let Some(position) = (first..first.saturating_add(count))
                .find(|&position| selection.is_selected(position))
            {
                cursor_on_selection.set(Some(position));
            }
        });
        let view = gtk::ColumnView::new(Some(selection.clone()));
        view.set_show_row_separators(true);
        view.add_css_class("file-list");
        let mouse = Rc::new(MouseSelection::default());
        let name_cells = NameCells::default();
        let name_column = gtk::ColumnViewColumn::new(
            Some(crate::tr!("Имя")),
            Some(name_factory(&selection, &cursor, &mouse, &name_cells)),
        );
        name_column.set_expand(true);
        name_column.set_resizable(true);
        view.append_column(&name_column);
        let size_column = gtk::ColumnViewColumn::new(
            Some(crate::tr!("Размер")),
            Some(text_factory(1.0, &selection, &cursor, &mouse, |entry| {
                entry.size.map_or_else(|| "—".into(), size_text)
            })),
        );
        size_column.set_fixed_width(92);
        size_column.set_resizable(true);
        view.append_column(&size_column);
        let date_column = gtk::ColumnViewColumn::new(
            Some(crate::tr!("Изменён")),
            Some(text_factory(0.0, &selection, &cursor, &mouse, |entry| {
                entry
                    .modified
                    .and_then(date_text)
                    .unwrap_or_else(|| "—".into())
            })),
        );
        date_column.set_fixed_width(145);
        date_column.set_resizable(true);
        view.append_column(&date_column);
        let background = gtk::GestureClick::builder().button(3).build();
        let reset_cursor = gtk::GestureClick::builder()
            .button(0)
            .propagation_phase(gtk::PropagationPhase::Capture)
            .build();
        let marks = mouse.clone();
        reset_cursor.connect_pressed(move |_, _, _, _| marks.insert_mode.set(false));
        view.add_controller(reset_cursor);
        let mouse_context = mouse.clone();
        background.connect_pressed(move |gesture, _, x, y| {
            if let Some(view) = gesture.widget() {
                if let Some(context) = mouse_context.context.borrow().as_ref() {
                    context(None, &view, x, y);
                }
            }
        });
        view.add_controller(background);
        let filter_bar = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        filter_bar.set_visible(false);
        let filter_entry = gtk::SearchEntry::builder()
            .hexpand(true)
            .placeholder_text(crate::tr!("Фильтр по имени"))
            .build();
        let query = filter_query.clone();
        let marks = mouse.clone();
        let current = cursor.clone();
        let model = filtered.downgrade();
        filter_entry.connect_changed(move |entry| {
            let next = entry.text().to_lowercase();
            let change = {
                let previous = query.borrow();
                if next == *previous {
                    return;
                }
                if next.contains(previous.as_str()) {
                    gtk::FilterChange::MoreStrict
                } else if previous.contains(next.as_str()) {
                    gtk::FilterChange::LessStrict
                } else {
                    gtk::FilterChange::Different
                }
            };
            let empty = next.is_empty();
            let previous = query.replace(next);
            marks.marked.borrow_mut().clear();
            current.set(None);
            if let Some(model) = model.upgrade() {
                if empty {
                    model.set_filter(gtk::Filter::NONE);
                } else if previous.is_empty() {
                    model.set_filter(Some(&filter));
                } else {
                    filter.changed(change);
                }
            }
        });
        let clear = gtk::Button::from_icon_name("window-close-symbolic");
        clear.set_tooltip_text(Some(crate::tr!("Закрыть фильтр")));
        let weak_entry = filter_entry.downgrade();
        let weak_bar = filter_bar.downgrade();
        clear.connect_clicked(move |_| {
            if let Some(entry) = weak_entry.upgrade() {
                entry.set_text("");
            }
            if let Some(bar) = weak_bar.upgrade() {
                bar.set_visible(false);
            }
        });
        filter_bar.append(&filter_entry);
        filter_bar.append(&clear);
        root.append(&filter_bar);
        let scroller = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .child(&view)
            .build();
        root.append(&scroller);

        let info = gtk::Label::new(Some(crate::tr!("Читаю каталог…")));
        info.set_xalign(0.0);
        info.set_ellipsize(pango::EllipsizeMode::End);
        info.add_css_class("pane-info");
        root.append(&info);
        Self {
            name,
            root,
            bar,
            title_bar: bar_title,
            path_bar,
            options_nav,
            address,
            up,
            view,
            detail_columns: [size_column, date_column],
            selection,
            cursor,
            mouse,
            name_cells,
            location: RefCell::new(None),
            pending: RefCell::new(None),
            request: Cell::new(0),
            navigation_request: Cell::new(0),
            loading: Cell::new(false),
            applying_listing: Cell::new(false),
            store,
            rows: RefCell::new(Vec::new()),
            filtered,
            show_parent: Cell::new(false),
            scroller,
            filter_bar,
            filter_entry,
            filter_query,
            completion_dirty: Cell::new(true),
            info,
            indicator,
        }
    }

    pub fn set_compact(&self, compact: bool) {
        for column in &self.detail_columns {
            column.set_visible(!compact);
        }
        if compact {
            self.view.add_css_class("compact-list");
        } else {
            self.view.remove_css_class("compact-list");
        }
        self.name_cells.apply_compact(compact);
    }

    pub fn set_thumbnails(&self, thumbnails: bool) {
        self.name_cells.apply_thumbnails(thumbnails);
    }

    pub fn is_compact(&self) -> bool {
        self.view.has_css_class("compact-list")
    }

    pub fn set_active(&self, active: bool) {
        self.indicator.set_visible(active);
    }

    pub fn set_parent_row(&self, enabled: bool) {
        self.show_parent.set(enabled);
        let had_parent = self.is_parent_row(0);
        let has_parent = enabled
            && self
                .location
                .borrow()
                .as_ref()
                .is_some_and(Location::has_parent);
        if had_parent == has_parent {
            return;
        }
        let shift = |row: u32| {
            if has_parent {
                Some(row + 1)
            } else {
                row.checked_sub(1)
            }
        };
        let cursor = self.cursor.get().and_then(shift);
        let mut marked = self.mouse.marked.borrow_mut();
        *marked = marked.iter().copied().filter_map(shift).collect();
        drop(marked);
        if has_parent {
            self.store
                .insert(0, &glib::BoxedAnyObject::new(Row::Parent));
        } else {
            self.store.remove(0);
        }
        self.cursor.set(cursor);
        self.update_info();
    }

    pub fn set_listing(&self, listing: Listing) {
        let same = self.location.borrow().as_ref() == Some(&listing.location);
        let had_parent = self.is_parent_row(0);
        let has_parent = self.show_parent.get() && listing.location.has_parent();
        let prefix = u32::from(has_parent);
        let unchanged_edges =
            (same && matches!(listing.location, Location::Local(_)) && had_parent == has_parent)
                .then(|| {
                    let rows = self.rows.borrow();
                    let leading = rows
                        .iter()
                        .zip(&listing.entries)
                        .take_while(|(old, new)| old.entry.as_ref() == *new)
                        .count();
                    let trailing = rows[leading..]
                        .iter()
                        .rev()
                        .zip(listing.entries[leading..].iter().rev())
                        .take_while(|(old, new)| old.entry.as_ref() == *new)
                        .count();
                    (leading, trailing)
                });
        if unchanged_edges.is_some_and(|(leading, _)| {
            leading == listing.entries.len() && leading == self.rows.borrow().len()
        }) {
            return;
        }
        self.completion_dirty.set(true);
        self.applying_listing.set(true);
        let insert_mode = self.mouse.insert_mode.replace(false);
        let adjustment = self.scroller.vadjustment();
        let scroll = if same { adjustment.value() } else { 0.0 };
        if !same {
            self.filter_entry.set_text("");
        }
        let restore = gtk::Bitset::new_empty();
        let mut new_cursor = None;
        let marked = self.mouse.marked.take();
        let mut new_marks = self.mouse.marked.borrow_mut();
        if same {
            let selected = self.selected_rows();
            let cursor = self.cursor.get();
            if had_parent && has_parent && cursor == Some(0) {
                new_cursor = Some(0);
            }
            let interesting = selected.copy();
            for row in marked.iter().copied().chain(cursor) {
                interesting.add(row);
            }
            let old: Vec<_> = indices(&interesting)
                .filter_map(|row| self.item(row).map(|entry| (row, entry)))
                .collect();
            let by_path: HashMap<_, _> = old
                .iter()
                .filter_map(|(row, entry)| Some((row_path(entry)?, (*row, entry))))
                .collect();
            // A fresh load has nothing to restore. For a refresh, matching
            // by path keeps even a Select All refresh linear. Do not carry
            // the selection over to a different object at the same path.
            if !by_path.is_empty() {
                let filter = self.filter_query.borrow();
                for (row, entry) in listing
                    .entries
                    .iter()
                    .filter(|entry| {
                        filter.is_empty() || entry.name.to_lowercase().contains(filter.as_str())
                    })
                    .enumerate()
                {
                    if let Some(&(old, _)) = row_path(entry)
                        .and_then(|path| by_path.get(&path))
                        .filter(|(_, prev)| {
                            prev.kind == entry.kind
                                && prev.identity == entry.identity
                                && prev.remote_identity == entry.remote_identity
                        })
                    {
                        let row = row as u32 + prefix;
                        if selected.contains(old) {
                            restore.add(row);
                        }
                        if marked.contains(&old) {
                            new_marks.insert(row);
                        }
                        if cursor == Some(old) {
                            new_cursor = Some(row);
                        }
                    }
                }
            }
        }
        drop(new_marks);
        *self.location.borrow_mut() = Some(listing.location);
        if let Some((leading, trailing)) = unchanged_edges {
            self.patch_local_rows(listing.entries, prefix, leading, trailing);
        } else {
            let rows: Vec<_> = listing.entries.into_iter().map(StoredRow::new).collect();
            let objects: Vec<_> = has_parent
                .then(|| glib::BoxedAnyObject::new(Row::Parent))
                .into_iter()
                .chain(rows.iter().map(|row| row.object.clone()))
                .collect();
            self.store.splice(0, self.store.n_items(), &objects);
            self.rows.replace(rows);
        }
        self.selection.set_selection(
            &restore,
            &gtk::Bitset::new_range(0, self.filtered.n_items()),
        );
        self.cursor.set(new_cursor);
        self.mouse
            .insert_mode
            .set(insert_mode && new_cursor.is_some());
        self.applying_listing.set(false);
        self.update_info();
        // Let GTK keep the scroll anchor on a retained row. At the very top
        // show new first rows rather than anchoring to the former first row.
        if unchanged_edges.is_none() || scroll <= adjustment.lower() + 0.5 {
            let weak = adjustment.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(adjustment) = weak.upgrade() {
                    adjustment.set_value(scroll);
                }
            });
        }
    }

    fn patch_local_rows(&self, entries: Vec<Entry>, prefix: u32, leading: usize, trailing: usize) {
        let mut rows = self.rows.borrow_mut();
        let old_end = rows.len() - trailing;
        let old = &rows[leading..old_end];
        let new_len = entries.len() - leading - trailing;
        let mut by_path = HashMap::new();
        if new_len > 0 {
            by_path.extend(
                old.iter().enumerate().filter_map(|(index, row)| {
                    Some((row.entry.location.local_path()?, (index, row)))
                }),
            );
        }
        let mut retained = Vec::new();
        let new: Vec<_> = entries
            .into_iter()
            .skip(leading)
            .take(new_len)
            .enumerate()
            .map(|(index, entry)| {
                if let Some(&(before, row)) = entry
                    .location
                    .local_path()
                    .and_then(|path| by_path.get(path))
                    .filter(|(_, row)| row.entry.as_ref() == &entry)
                {
                    // Unchanged local entries keep their relative order: the
                    // directory-first/name/path sort key is unchanged as well.
                    retained.push((before, index));
                    row.clone()
                } else {
                    StoredRow::new(entry)
                }
            })
            .collect();
        let edits = row_edits(old.len(), new_len, retained.into_iter());
        for edit in edits.into_iter().rev() {
            let objects: Vec<_> = new[edit.new].iter().map(|row| row.object.clone()).collect();
            self.store.splice(
                prefix + (leading + edit.old.start) as u32,
                edit.old.len() as u32,
                &objects,
            );
        }
        rows.splice(leading..old_end, new);
    }

    pub fn advance_navigation(&self) -> u64 {
        let generation = self.navigation_request.get().wrapping_add(1);
        self.navigation_request.set(generation);
        generation
    }

    pub fn select_path(&self, path: &std::path::Path) {
        self.filter_entry.set_text("");
        if let Some(row) = (0..self.filtered.n_items()).find(|&row| {
            self.item(row)
                .is_some_and(|entry| entry.location.local_path() == Some(path))
        }) {
            self.selection.select_item(row, true);
            self.cursor.set(Some(row));
            let weak = self.scroller.vadjustment().downgrade();
            let fraction = f64::from(row) / f64::from(self.filtered.n_items());
            glib::idle_add_local_once(move || {
                if let Some(adjustment) = weak.upgrade() {
                    adjustment.set_value(adjustment.upper() * fraction);
                }
            });
        }
    }

    pub fn focus_filter(&self) {
        self.filter_bar.set_visible(true);
        self.filter_entry.grab_focus();
        self.filter_entry.select_region(0, -1);
    }

    pub fn update_info(&self) {
        self.info.set_text(&if self.loading.get() {
            crate::tr!("Читаю каталог…").into()
        } else if self.location.borrow().is_none() {
            crate::tr!("Нет открытого каталога").into()
        } else {
            let total = self.file_count();
            let selected = self.selected_rows().size();
            if total == 0 {
                if self
                    .location
                    .borrow()
                    .as_ref()
                    .is_some_and(Location::is_network_root)
                {
                    crate::tr!("Сетевые ресурсы не найдены. Ctrl+L — ввести адрес").into()
                } else {
                    crate::tr!("В этой папке нет видимых объектов").into()
                }
            } else if selected == 0 {
                crate::trf!("Объектов: {total}", total = total)
            } else {
                crate::trf!(
                    "Выбрано: {selected} из {total}",
                    selected = selected,
                    total = total
                )
            }
        });
    }

    pub fn is_parent_row(&self, index: u32) -> bool {
        index == 0 && self.filtered.item(0).as_ref().is_some_and(Row::is_parent)
    }

    fn file_count(&self) -> u32 {
        self.filtered.n_items() - u32::from(self.is_parent_row(0))
    }

    pub fn selected_rows(&self) -> gtk::Bitset {
        let start = u32::from(self.is_parent_row(0));
        self.selection
            .selection_in_range(start, self.filtered.n_items() - start)
    }

    pub fn selected_kinds(&self, selected: &gtk::Bitset) -> impl Iterator<Item = Kind> {
        // Select All can cover a large directory. Use the row cache whenever
        // its indices match the visible model, without cloning paths or names.
        let cached = (!self.applying_listing.get() && self.filter_query.borrow().is_empty())
            .then(|| (self.rows.borrow(), u32::from(self.is_parent_row(0))));
        indices(selected).map(move |index| {
            if let Some((rows, prefix)) = &cached {
                return index
                    .checked_sub(*prefix)
                    .and_then(|i| rows.get(i as usize))
                    .map_or(Kind::Other, |row| row.entry.kind);
            }
            self.filtered
                .item(index)
                .and_downcast::<glib::BoxedAnyObject>()
                .and_then(|object| object.borrow::<Row>().entry().map(|entry| entry.kind))
                .unwrap_or(Kind::Other)
        })
    }

    pub fn item(&self, index: u32) -> Option<Entry> {
        let item = self
            .filtered
            .item(index)?
            .downcast::<glib::BoxedAnyObject>()
            .ok()?;
        item.borrow::<Row>().entry().cloned()
    }

    pub fn local_dir(&self) -> Option<PathBuf> {
        self.location
            .borrow()
            .as_ref()?
            .local_path()
            .map(ToOwned::to_owned)
    }

    pub fn select_matching(&self, files_only: bool, mode: gdk::Key) {
        let selection = gtk::Bitset::new_empty();
        let mask = gtk::Bitset::new_range(0, self.filtered.n_items());
        for index in u32::from(self.is_parent_row(0))..self.filtered.n_items() {
            let selected = self.selection.is_selected(index);
            let eligible = !files_only
                || self
                    .item(index)
                    .is_some_and(|entry| entry.kind == Kind::File);
            if if eligible {
                match mode {
                    gdk::Key::KP_Add => true,
                    gdk::Key::KP_Multiply => !selected,
                    _ => false,
                }
            } else {
                selected
            } {
                selection.add(index);
            }
        }
        self.selection.set_selection(&selection, &mask);
    }

    pub fn cursor_index(&self) -> Option<u32> {
        self.cursor.get()
    }

    pub fn row_menu_anchor(&self, position: u32) -> Option<gdk::Rectangle> {
        // ColumnView recycles cells on scroll; the bound object, not its
        // numeric position, identifies a cell across insertions and filters.
        let item = self
            .filtered
            .item(position)
            .and_downcast::<glib::BoxedAnyObject>()?;
        let cell = self.name_cells.bound.borrow().get(&item)?.upgrade()?;
        if !cell.is_mapped() {
            return None;
        }
        let bounds = cell.compute_bounds(&self.view)?;
        let top = (bounds.y().ceil() as i32).max(self.list_top());
        let bottom = ((bounds.y() + bounds.height()).floor() as i32).min(self.view.height());
        (bottom > top).then(|| gdk::Rectangle::new(self.menu_x(), top, 1, bottom - top))
    }

    pub fn list_menu_anchor(&self) -> gdk::Rectangle {
        gdk::Rectangle::new(self.menu_x(), self.list_top(), 1, 1)
    }

    fn menu_x(&self) -> i32 {
        (self.view.width() / 3).min(150)
    }

    fn list_top(&self) -> i32 {
        self.view
            .first_child()
            .filter(|child| child.css_name() == "header" && child.is_mapped())
            .and_then(|header| header.compute_bounds(&self.view))
            .map_or(0, |bounds| (bounds.y() + bounds.height()).ceil() as i32)
    }

    pub fn scroll_to_row(&self, position: u32) -> bool {
        // GtkColumnView::scroll_to needs GTK 4.12; the list action is also
        // available on the older GTK used by our Debian 12 package.
        let arg = position.to_variant();
        let scroll = |widget: &gtk::Widget| {
            widget
                .activate_action("list.scroll-to-item", Some(&arg))
                .is_ok()
        };
        scroll(self.view.upcast_ref())
            || std::iter::successors(self.view.first_child(), |child| child.next_sibling())
                .any(|child| scroll(&child))
    }

    pub fn file_list_has_focus(&self) -> bool {
        self.view
            .root()
            .and_then(|root| root.focus())
            .is_some_and(|focus| {
                focus == *self.view.upcast_ref::<gtk::Widget>() || focus.is_ancestor(&self.view)
            })
    }

    pub fn insert_cursor(&self) -> Option<u32> {
        self.mouse
            .insert_mode
            .get()
            .then(|| self.cursor.get())
            .flatten()
    }

    pub fn end_insert_mode(&self) {
        self.mouse.insert_mode.set(false);
        self.update_info();
    }

    pub fn toggle_cursor_selection(&self) {
        let count = self.filtered.n_items();
        if self.loading.get() || count == 0 {
            return;
        }
        let position = self
            .cursor
            .get()
            .filter(|&position| position < count)
            .unwrap_or(0);
        self.mouse.marked.borrow_mut().remove(&position);
        if !self.is_parent_row(position) {
            if self.selection.is_selected(position) {
                self.selection.unselect_item(position);
            } else {
                self.selection.select_item(position, false);
            }
        }
        self.mouse.insert_mode.set(true);
        self.move_insert_cursor_to((position + 1).min(count - 1));
    }

    pub fn move_insert_cursor(&self, forward: bool) -> bool {
        let count = self.filtered.n_items();
        if !self.mouse.insert_mode.get() || self.loading.get() || count == 0 {
            return false;
        }
        let position = self.cursor.get().unwrap_or(0);
        self.move_insert_cursor_to(if forward {
            position.saturating_add(1).min(count - 1)
        } else {
            position.saturating_sub(1)
        });
        true
    }

    fn move_insert_cursor_to(&self, next: u32) {
        self.cursor.set(Some(next));
        let _ = self
            .view
            .activate_action("list.scroll-to-item", Some(&next.to_variant()));
        let name = if self.is_parent_row(next) {
            Some("..".to_owned())
        } else {
            self.item(next).map(|entry| entry.name)
        };
        if let Some(name) = name {
            self.report_info(&crate::trf!(
                "Выбрано: {} из {} · Курсор: {}",
                self.selected_rows().size(),
                self.file_count(),
                name
            ));
        }
    }

    pub fn report_info(&self, message: &str) {
        self.info.set_text(message);
    }

    pub fn set_mouse_selection(&self, right: bool, icon: bool, touch_only: bool) {
        self.mouse.right.set(right);
        self.mouse.icon.set(icon);
        self.mouse.touch_only.set(touch_only);
    }

    pub fn connect_context_menu(
        &self,
        callback: impl Fn(Option<u32>, &gtk::Widget, f64, f64) + 'static,
    ) {
        self.mouse.context.replace(Some(Box::new(callback)));
    }

    pub fn complete_address(&self, include_files: bool) {
        self.completion_dirty.set(false);
        let model = gtk::ListStore::new(&[String::static_type()]);
        let completion = gtk::EntryCompletion::new();
        completion.set_model(Some(&model));
        completion.set_text_column(0);
        self.address.set_completion(Some(&completion));
        for row in 0..self.filtered.n_items() {
            let Some(entry) = self.item(row) else {
                continue;
            };
            if entry.kind != Kind::Directory && !include_files {
                continue;
            }
            if entry.location.wfx().is_some() && entry.kind == Kind::Directory {
                model.insert_with_values(None, &[(0, &entry.location.label())]);
                continue;
            }
            let Some(path) = entry.location.local_path().and_then(|path| path.to_str()) else {
                continue;
            };
            model.insert_with_values(None, &[(0, &path)]);
        }
    }

    pub fn ensure_completion(&self, include_files: bool) {
        if self.completion_dirty.get() || self.address.completion().is_none() {
            self.complete_address(include_files);
        }
    }

    pub fn document_target(&self) -> Option<(PathBuf, crate::files::FileIdentity)> {
        let entry = self.document_entry()?;
        Some((entry.location.local_path()?.to_path_buf(), entry.identity?))
    }

    pub fn document_entry(&self) -> Option<Entry> {
        let index = self
            .cursor_index()
            .or_else(|| indices(&self.selected_rows()).next())?;
        let entry = self.item(index)?;
        (entry.kind == Kind::File).then_some(entry)
    }

    pub fn file_at_cursor(&self) -> Option<(PathBuf, crate::files::FileIdentity)> {
        let index = self.cursor.get()?;
        if !self.selection.is_selected(index) {
            return None;
        }
        let entry = self.item(index)?;
        Some((entry.location.local_path()?.to_path_buf(), entry.identity?))
    }

    pub fn selected_files(&self) -> Vec<(PathBuf, crate::files::FileIdentity)> {
        self.selected_entries()
            .into_iter()
            .filter_map(|entry| Some((entry.location.local_path()?.to_path_buf(), entry.identity?)))
            .collect()
    }

    pub fn selected_entries(&self) -> Vec<Entry> {
        indices(&self.selected_rows())
            .filter_map(|index| self.item(index))
            .collect()
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        if let Some(task) = self.pending.get_mut().take() {
            task.abort();
        }
    }
}

fn icon_button(icon: &str, hint: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(hint));
    button.update_property(&[gtk::accessible::Property::Label(hint)]);
    button.add_css_class("flat");
    button
}

fn paint_row(item: &gtk::ListItem, mouse: &MouseSelection) {
    if let Some(cell) = item.child() {
        let marked = mouse.marked.borrow().contains(&item.position());
        if item.is_selected() && marked {
            cell.add_css_class("right-selection");
        } else {
            cell.remove_css_class("right-selection");
        }
    }
}

fn row_context(
    item: &gtk::ListItem,
    cell: &impl IsA<gtk::Widget>,
    selection: &glib::WeakRef<gtk::MultiSelection>,
    cursor: &Rc<RowCursor>,
    mouse: &Rc<MouseSelection>,
) {
    let paint = paint_row;
    let options = mouse.clone();
    item.connect_selected_notify(move |item| paint(item, &options));
    let options = mouse.clone();
    item.connect_position_notify(move |item| paint(item, &options));
    let right = gtk::GestureClick::builder()
        .button(3)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let generation = Rc::new(Cell::new(0u64));
    let token = generation.clone();
    let started_selected = Rc::new(Cell::new(false));
    let long_press = Rc::new(Cell::new(false));
    let was_selected = started_selected.clone();
    let held = long_press.clone();
    let weak_item = item.downgrade();
    let weak_selection = selection.clone();
    let mouse_options = mouse.clone();
    let focused = cursor.clone();
    right.connect_pressed(move |gesture, _, x, y| {
        let (Some(item), Some(selection)) = (weak_item.upgrade(), weak_selection.upgrade()) else {
            return;
        };
        let position = item.position();
        if position == gtk::INVALID_LIST_POSITION {
            return;
        }
        focused.set(Some(position));
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if item.item().as_ref().is_some_and(Row::is_parent) {
            return;
        }
        mouse_options
            .marked
            .borrow_mut()
            .retain(|&row| selection.is_selected(row));
        mouse_options.marked.borrow_mut().insert(position);
        if !mouse_options.right.get() {
            if !selection.is_selected(position) {
                selection.select_item(position, true);
            }
            paint(&item, &mouse_options);
            if let Some(context) = mouse_options.context.borrow().as_ref() {
                if let Some(widget) = gesture.widget() {
                    context(Some(position), &widget, x, y);
                }
            }
            return;
        }
        let selected = selection.is_selected(position);
        was_selected.set(selected);
        held.set(false);
        if !selected {
            selection.select_item(position, false);
        }
        paint(&item, &mouse_options);
        let marker = token.get().wrapping_add(1);
        token.set(marker);
        let token = token.clone();
        let options = mouse_options.clone();
        let used = gesture.downgrade();
        let held = held.clone();
        glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
            if token.get() == marker {
                held.set(true);
                if let Some(context) = options.context.borrow().as_ref() {
                    if let Some(widget) = used.upgrade().and_then(|gesture| gesture.widget()) {
                        context(Some(position), &widget, x, y);
                    }
                }
            }
        });
    });
    let cancel = generation.clone();
    let release_mouse = mouse.clone();
    let release_item = item.downgrade();
    let release_selection = selection.clone();
    right.connect_released(move |_, _, _, _| {
        // In right-button mode a short click toggles just this row.
        cancel.set(cancel.get().wrapping_add(1));
        if release_mouse.right.get() && started_selected.get() && !long_press.get() {
            if let (Some(item), Some(selection)) =
                (release_item.upgrade(), release_selection.upgrade())
            {
                if selection.is_selected(item.position()) {
                    release_mouse.marked.borrow_mut().remove(&item.position());
                    selection.unselect_item(item.position());
                }
            }
        }
    });
    cell.add_controller(right);
}

fn file_row_widgets(cell: &gtk::Box) -> (gtk::Image, gtk::Picture, gtk::Box, gtk::Label) {
    let icon = cell.first_child().and_downcast::<gtk::Image>().unwrap();
    let thumbnail = icon.next_sibling().and_downcast::<gtk::Picture>().unwrap();
    let marker = thumbnail.next_sibling().and_downcast::<gtk::Box>().unwrap();
    let label = cell.last_child().and_downcast::<gtk::Label>().unwrap();
    (icon, thumbnail, marker, label)
}

fn set_row_thumbnail_mode(cell: &gtk::Box, compact: bool, thumbnails: bool) {
    let (icon, thumbnail, _, _) = file_row_widgets(cell);
    let has_thumbnail = cell.has_css_class("has-thumbnail");
    thumbnail.set_visible(!compact && thumbnails && has_thumbnail);
    icon.set_visible(compact || !thumbnails || !has_thumbnail);
}

fn apply_row_thumbnail(cell: &gtk::Box, texture: &gdk::Texture, compact: bool, thumbnails: bool) {
    let (icon, thumbnail, _, _) = file_row_widgets(cell);
    cell.add_css_class("has-thumbnail");
    thumbnail.set_paintable(Some(texture));
    thumbnail.set_visible(!compact && thumbnails);
    icon.set_visible(compact || !thumbnails);
}

fn image_thumbnail_key(entry: &Entry) -> Option<ThumbnailKey> {
    if entry.kind != Kind::File {
        return None;
    }
    let path = entry.location.local_path()?;
    let identity = entry.identity?;
    crate::preview::is_image_path(path).then(|| (path.to_path_buf(), identity))
}

fn request_row_thumbnail(
    item: &gtk::ListItem,
    object: &glib::BoxedAnyObject,
    cell: &gtk::Box,
    cells: &NameCells,
) {
    if !cells.thumbnails.get() {
        return;
    }
    let key = {
        let row = object.borrow::<Row>();
        row.entry().and_then(image_thumbnail_key)
    };
    let Some(key) = key else {
        return;
    };
    let cached = THUMBNAIL_CACHE.with(|cache| cache.borrow().get(&key).cloned());
    if let Some(cached) = cached {
        if let Some(texture) = cached {
            apply_row_thumbnail(cell, &texture, cells.compact.get(), cells.thumbnails.get());
        }
        return;
    }

    let weak_item = item.downgrade();
    let weak_cell = cell.downgrade();
    let object = object.clone();
    let cells = cells.clone();
    glib::spawn_future_local(async move {
        let (path, identity) = key.clone();
        let result =
            gio::spawn_blocking(move || crate::preview::cached_thumbnail(&path, identity, 128, 96))
                .await;
        let texture = result
            .ok()
            .and_then(Result::ok)
            .map(crate::preview::texture);
        THUMBNAIL_CACHE.with(|cache| {
            let mut cache = cache.borrow_mut();
            if cache.len() >= 512 {
                cache.clear();
            }
            cache.insert(key, texture.clone());
        });
        let Some(item) = weak_item.upgrade() else {
            return;
        };
        if item.item().is_none_or(|current| current != object) {
            return;
        }
        let Some(cell) = weak_cell.upgrade() else {
            return;
        };
        if !cells.thumbnails.get() {
            return;
        }
        if let Some(texture) = texture {
            apply_row_thumbnail(&cell, &texture, cells.compact.get(), true);
        }
    });
}

fn attach_icon_selection(
    target: &impl IsA<gtk::Widget>,
    item: &glib::WeakRef<gtk::ListItem>,
    selection: &glib::WeakRef<gtk::MultiSelection>,
    mouse: &Rc<MouseSelection>,
) {
    let icon = gtk::GestureClick::builder()
        .button(1)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let weak_item = item.clone();
    let weak_selection = selection.clone();
    let mouse = Rc::clone(mouse);
    icon.connect_pressed(move |gesture, _, _, _| {
        if !mouse.icon.get()
            || mouse.touch_only.get()
                && gesture
                    .current_event_device()
                    .is_none_or(|device| device.source() != gdk::InputSource::Touchscreen)
        {
            return;
        }
        if let (Some(item), Some(selection)) = (weak_item.upgrade(), weak_selection.upgrade()) {
            let position = item.position();
            if position == gtk::INVALID_LIST_POSITION
                || item.item().as_ref().is_some_and(Row::is_parent)
            {
                return;
            }
            if selection.is_selected(position) {
                selection.unselect_item(position);
            } else {
                selection.select_item(position, false);
            }
            gesture.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    target.add_controller(icon);
}

fn attach_parent_activation(
    target: &impl IsA<gtk::Widget>,
    item: &glib::WeakRef<gtk::ListItem>,
    mouse: &Rc<MouseSelection>,
) {
    let click = gtk::GestureClick::builder()
        .button(1)
        .propagation_phase(gtk::PropagationPhase::Capture)
        .build();
    let weak_item = item.clone();
    let mouse = Rc::clone(mouse);
    click.connect_pressed(move |gesture, _, _, _| {
        let (Some(item), Some(widget)) = (weak_item.upgrade(), gesture.widget()) else {
            return;
        };
        let position = item.position();
        if position == gtk::INVALID_LIST_POSITION
            || !item.item().as_ref().is_some_and(Row::is_parent)
        {
            return;
        }
        let Some(view) = widget
            .ancestor(gtk::ColumnView::static_type())
            .and_downcast::<gtk::ColumnView>()
        else {
            return;
        };

        // A parent row reacts to one click. The short guard keeps a double
        // click from navigating twice when the next listing appears quickly.
        let now = Instant::now();
        let repeated = mouse
            .parent_navigation
            .replace(Some(now))
            .is_some_and(|previous| now.duration_since(previous) < Duration::from_millis(450));
        gesture.set_state(gtk::EventSequenceState::Claimed);
        if !repeated {
            view.emit_by_name::<()>("activate", &[&position]);
        }
    });
    target.add_controller(click);
}

fn name_factory(
    selection: &gtk::MultiSelection,
    cursor: &Rc<RowCursor>,
    mouse: &Rc<MouseSelection>,
    cells: &NameCells,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let selection = selection.downgrade();
    let cursor = cursor.clone();
    let setup_mouse = mouse.clone();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let image = gtk::Image::new();
        image.set_pixel_size(16);
        image.add_css_class("file-icon");
        let thumbnail = gtk::Picture::builder()
            .can_shrink(true)
            .content_fit(gtk::ContentFit::Cover)
            .width_request(64)
            .height_request(50)
            .visible(false)
            .build();
        thumbnail.add_css_class("file-thumbnail");
        let marker = gtk::Box::new(gtk::Orientation::Vertical, 0);
        marker.set_size_request(9, 9);
        marker.set_valign(gtk::Align::Center);
        marker.set_visible(false);
        marker.add_css_class("label-marker");
        let label = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::End)
            .hexpand(true)
            .build();
        label.add_css_class("file-name-label");
        let cell = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        cell.add_css_class("file-name-cell");
        cell.append(&image);
        cell.append(&thumbnail);
        cell.append(&marker);
        cell.append(&label);
        item.set_child(Some(&cell));

        row_context(item, &cell, &selection, &cursor, &setup_mouse);
        let drag = gtk::DragSource::builder()
            .actions(gdk::DragAction::COPY)
            .build();
        let source = selection.clone();
        let row = item.downgrade();
        drag.connect_prepare(move |_, _, _| {
            let selection = source.upgrade()?;
            let row = row.upgrade()?;
            let position = row.position();
            if position == gtk::INVALID_LIST_POSITION
                || row.item().as_ref().is_some_and(Row::is_parent)
            {
                return None;
            }
            let selected = if selection.is_selected(position) {
                selection.selection()
            } else {
                gtk::Bitset::new_range(position, 1)
            };
            if selected.size() > 1024 {
                return None;
            }
            let (rest, first) = gtk::BitsetIter::init_first(&selected)?;
            let uris: Option<Vec<_>> = std::iter::once(first)
                .chain(rest)
                .map(|row| {
                    let object = selection.item(row).and_downcast::<glib::BoxedAnyObject>()?;
                    let row = object.borrow::<Row>();
                    Some(gio::File::for_path(row.entry()?.location.local_path()?).uri())
                })
                .collect();
            let list = uris?.join("\r\n") + "\r\n";
            Some(gdk::ContentProvider::for_bytes(
                "text/uri-list",
                &glib::Bytes::from_owned(list),
            ))
        });
        cell.add_controller(drag);
        let weak_item = item.downgrade();
        let weak_selection = selection.clone();
        attach_icon_selection(&image, &weak_item, &weak_selection, &setup_mouse);
        attach_icon_selection(&thumbnail, &weak_item, &weak_selection, &setup_mouse);
        attach_parent_activation(&cell, &weak_item, &setup_mouse);
    });
    let rows = mouse.clone();
    let bound = cells.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let object = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let row = object.borrow::<Row>();
        let entry = row.entry();
        let cell = item.child().and_downcast::<gtk::Box>().unwrap();
        let (image, thumbnail, marker, label) = file_row_widgets(&cell);
        cell.remove_css_class("has-thumbnail");
        thumbnail.set_paintable(gdk::Paintable::NONE);
        thumbnail.set_visible(false);
        image.set_visible(true);
        marker.set_visible(false);
        crate::window::labels::apply_color(&marker, None);
        item.set_selectable(entry.is_some());
        image.set_icon_name(Some(match entry.map(|entry| entry.kind) {
            None => "go-up-symbolic",
            Some(Kind::Directory) => "folder-symbolic",
            Some(Kind::Network) => "network-server-symbolic",
            Some(Kind::File) => "text-x-generic-symbolic",
            Some(Kind::Link) => "emblem-symbolic-link-symbolic",
            Some(Kind::Other) => "unknown-symbolic",
        }));
        label.set_text(entry.map_or("..", |entry| &entry.name));
        label.set_tooltip_text(Some(
            entry.map_or(crate::tr!("На уровень выше"), |entry| {
                &entry.name
            }),
        ));
        if let Some(entry) = entry {
            crate::window::labels::apply_color(&marker, entry.label.as_deref());
            marker.set_visible(entry.label.is_some());
        }
        paint_row(item, &rows);
        drop(row);
        bound
            .bound
            .borrow_mut()
            .insert(object.clone(), cell.downgrade());
        bound
            .items
            .borrow_mut()
            .insert(object.clone(), item.downgrade());
        if bound.thumbnails.get() {
            request_row_thumbnail(item, &object, &cell, &bound);
        }
    });
    let unbound = cells.clone();
    factory.connect_unbind(move |_, item| {
        if let Some(object) = item
            .downcast_ref::<gtk::ListItem>()
            .and_then(gtk::ListItem::item)
            .and_downcast::<glib::BoxedAnyObject>()
        {
            unbound.bound.borrow_mut().remove(&object);
            unbound.items.borrow_mut().remove(&object);
        }
    });
    factory
}

fn text_factory(
    align: f32,
    selection: &gtk::MultiSelection,
    cursor: &Rc<RowCursor>,
    mouse: &Rc<MouseSelection>,
    format: impl Fn(&Entry) -> String + 'static,
) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let selection = selection.downgrade();
    let cursor = cursor.clone();
    let mouse = mouse.clone();
    factory.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let label = gtk::Label::builder()
            .xalign(align)
            .hexpand(true)
            .ellipsize(pango::EllipsizeMode::End)
            .build();
        label.add_css_class("file-detail");
        item.set_child(Some(&label));
        row_context(item, &label, &selection, &cursor, &mouse);
    });
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let object = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let label = item.child().and_downcast::<gtk::Label>().unwrap();
        let row = object.borrow::<Row>();
        let entry = row.entry();
        item.set_selectable(entry.is_some());
        label.set_text(&entry.map_or_else(String::new, &format));
    });
    factory
}

fn date_text(date: SystemTime) -> Option<String> {
    let seconds = match date.duration_since(UNIX_EPOCH) {
        Ok(delta) => i64::try_from(delta.as_secs()).ok()?,
        Err(delta) => -i64::try_from(delta.duration().as_secs()).ok()?,
    };
    Some(
        glib::DateTime::from_unix_local(seconds)
            .ok()?
            .format("%d.%m.%Y %H:%M")
            .ok()?
            .into(),
    )
}

pub(crate) fn size_text(bytes: u64) -> String {
    if bytes < 1024 {
        return crate::trf!("{bytes} Б", bytes = bytes);
    }
    let mut value = bytes as f64;
    for unit in [
        crate::tr!("КиБ"),
        crate::tr!("МиБ"),
        crate::tr!("ГиБ"),
        crate::tr!("ТиБ"),
        crate::tr!("ПиБ"),
        crate::tr!("ЭиБ"),
    ] {
        value /= 1024.0;
        if value < 1024.0 || unit == crate::tr!("ЭиБ") {
            return format!("{value:.1} {unit}");
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sparse_row_edits_preserve_the_runs_between_changes() {
        let mut old = Vec::from(["a", "c", "d", "e", "g"]);
        let new = ["a", "b", "c", "e", "f", "g"];
        let retained = [(0, 0), (1, 2), (3, 3), (4, 5)];
        let edits = row_edits(old.len(), new.len(), retained.into_iter());
        assert_eq!(edits.len(), 3);
        for edit in edits.into_iter().rev() {
            old.splice(edit.old, new[edit.new].iter().copied());
        }
        assert_eq!(old, new);
    }

    #[test]
    fn dense_row_edits_have_a_single_bounded_model_update() {
        let len = (MAX_ROW_EDITS + 1) * 2;
        let edits = row_edits(len, len, (1..len).step_by(2).map(|i| (i, i)));
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].old, 0..len);
        assert_eq!(edits[0].new, 0..len);
    }
}
