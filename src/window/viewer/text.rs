use super::*;

impl Panel {
    pub(super) fn reset_text_scroll(&self) {
        // Cancel any running scroll before clearing or replacing the buffer.
        // Otherwise GTK 4.14 can finish the animation while unmapping the view.
        self.text_area.vadjustment().set_value(0.0);
        self.text_area.hadjustment().set_value(0.0);
    }

    pub(super) fn set_text(&self, text: &str, page: Option<&html::Page>) {
        let buffer = gtk::TextBuffer::new(None::<&gtk::TextTagTable>);
        buffer.set_text(page.map_or(text, |page| &page.text));
        self.reset_text_scroll();
        self.text.set_monospace(page.is_none());
        self.text.set_buffer(Some(&buffer));
        self.text.set_tooltip_text(None);
        self.text.set_cursor_from_name(Some("text"));
        let scale = gtk::TextTag::builder().scale(1.0).build();
        buffer.tag_table().add(&scale);
        buffer.apply_tag(&scale, &buffer.start_iter(), &buffer.end_iter());
        self.scale.replace(Some(scale));
        let mut offset = 0;
        if let Some(page) = page {
            use html::Style::*;
            let mut link = gtk::TextTag::builder().underline(pango::Underline::Single);
            if let Some(color) = self
                .text
                .style_context()
                .lookup_color("theme_selected_bg_color")
            {
                link = link.foreground_rgba(&color);
            }
            let tags = [
                (
                    Heading,
                    gtk::TextTag::builder()
                        .weight(700)
                        .scale(1.65)
                        .pixels_above_lines(8)
                        .build(),
                ),
                (
                    Subheading,
                    gtk::TextTag::builder()
                        .weight(650)
                        .scale(1.25)
                        .pixels_above_lines(5)
                        .build(),
                ),
                (Bold, gtk::TextTag::builder().weight(700).build()),
                (
                    Italic,
                    gtk::TextTag::builder().style(pango::Style::Italic).build(),
                ),
                (Code, gtk::TextTag::builder().family("monospace").build()),
                (Link, link.build()),
            ];
            for (_, tag) in &tags {
                buffer.tag_table().add(tag);
            }
            for &(style, start, end) in &page.spans {
                if let Some((_, tag)) = tags.iter().find(|(kind, _)| *kind == style) {
                    buffer.apply_tag(
                        tag,
                        &buffer.iter_at_offset(start),
                        &buffer.iter_at_offset(end),
                    );
                }
            }
            if let Some(anchor) = self.current().and_then(|visit| visit.anchor) {
                offset = page.anchors.get(&anchor).copied().unwrap_or(0);
            }
        }
        let iter = buffer.iter_at_offset(offset);
        buffer.place_cursor(&iter);
        if offset > 0 {
            // GTK measures long pages in higher-priority idle callbacks.
            // An earlier scroll can stop at the provisional end of the page.
            let text = self.text.downgrade();
            glib::idle_add_local_once(move || {
                if let Some(text) = text.upgrade()
                    && text.is_mapped()
                    && text.buffer() == buffer
                    && buffer.cursor_position() == offset
                {
                    text.scroll_to_mark(&buffer.get_insert(), 0.0, true, 0.0, 0.0);
                }
            });
        }
    }

    fn page_link(
        &self,
        select: impl FnOnce(&html::Page) -> Option<&html::Link>,
    ) -> Option<(i32, i32, String)> {
        if !self.is_text() || self.mode.active_id().as_deref() == Some("source") {
            return None;
        }
        let native = self.native.borrow();
        let Some(Native::Text {
            html: Some(page), ..
        }) = &*native
        else {
            return None;
        };
        let link = select(page)?;
        Some((link.start, link.end, link.target.clone()))
    }

    pub(super) fn link_at(&self, offset: i32) -> Option<String> {
        self.page_link(|page| page.link_at(offset))
            .map(|(_, _, target)| target)
    }

    fn pointer_link(&self, x: f64, y: f64) -> Option<String> {
        let (x, y) =
            self.text
                .window_to_buffer_coords(gtk::TextWindowType::Widget, x as i32, y as i32);
        let iter = self.text.iter_at_location(x, y)?;
        self.link_at(iter.offset())
    }

    pub(super) fn jump_link(&self, reverse: bool) -> bool {
        let buffer = self.text.buffer();
        let offset = buffer.cursor_position();
        let selected = buffer.selection_bounds().is_some();
        let Some((start, end, target)) = self.page_link(|page| {
            if reverse {
                page.links.iter().rev().find(|link| link.start < offset)
            } else {
                page.links
                    .iter()
                    .find(|link| link.start > offset || !selected && link.start == offset)
            }
        }) else {
            return false;
        };
        buffer.select_range(&buffer.iter_at_offset(start), &buffer.iter_at_offset(end));
        self.text
            .scroll_to_mark(&buffer.get_insert(), 0.12, false, 0.0, 0.0);
        self.set_status(&target);
        true
    }

    pub(super) fn toggle_search(&self, show: bool) {
        if !self.is_text() {
            return;
        }
        self.search.set_visible(show);
        if show {
            self.query.grab_focus();
            self.query.select_region(0, -1);
        } else {
            self.text.grab_focus();
        }
    }

    pub(super) fn find_text(&self, reverse: bool, restart: bool) {
        let term = self.query.text();
        if term.is_empty() || !self.search.is_visible() || !self.is_text() {
            return;
        }
        let buffer = self.text.buffer();
        let flags = gtk::TextSearchFlags::CASE_INSENSITIVE | gtk::TextSearchFlags::TEXT_ONLY;
        let (start, end) = buffer.bounds();
        let selected = buffer.selection_bounds();
        let result = if reverse {
            let from = selected.map_or(end, |(a, _)| a);
            from.backward_search(&term, flags, None)
                .or_else(|| end.backward_search(&term, flags, None))
        } else {
            let from = if restart {
                start
            } else {
                selected.map_or(start, |(_, b)| b)
            };
            from.forward_search(&term, flags, None)
                .or_else(|| start.forward_search(&term, flags, None))
        };
        if let Some((a, b)) = result {
            buffer.select_range(&a, &b);
            self.text
                .scroll_to_mark(&buffer.get_insert(), 0.1, true, 0.0, 0.4);
            self.set_status(&crate::trf!("Строка {}", a.line() + 1));
        } else {
            self.set_status(crate::tr!("Совпадений нет."));
        }
    }
}

pub(super) fn connect(state: &Rc<Commander>) {
    let panel = &state.viewer;
    on_click(state, &panel.find, |s| s.viewer.toggle_search(true));
    on_click(state, &panel.dismiss, |s| s.viewer.toggle_search(false));
    on_click(state, &panel.previous, |s| s.viewer.find_text(true, false));
    on_click(state, &panel.next, |s| s.viewer.find_text(false, false));
    let weak = Rc::downgrade(state);
    panel.query.connect_search_changed(move |_| {
        if let Some(state) = weak.upgrade() {
            state.viewer.find_text(false, true);
        }
    });
    let weak = Rc::downgrade(state);
    panel.query.connect_activate(move |_| {
        if let Some(state) = weak.upgrade() {
            state.viewer.find_text(false, false);
        }
    });
    let text = panel.text.downgrade();
    panel.wrap.connect_toggled(move |button| {
        if let Some(text) = text.upgrade() {
            text.set_wrap_mode(if button.is_active() {
                gtk::WrapMode::WordChar
            } else {
                gtk::WrapMode::None
            });
        }
    });
    let motion = gtk::EventControllerMotion::new();
    let weak = Rc::downgrade(state);
    motion.connect_motion(move |_, x, y| {
        if let Some(state) = weak.upgrade() {
            let panel = &state.viewer;
            let target = panel.pointer_link(x, y);
            panel.text.set_cursor_from_name(Some(if target.is_some() {
                "pointer"
            } else {
                "text"
            }));
            panel.text.set_tooltip_text(target.as_deref());
        }
    });
    panel.text.add_controller(motion);
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_PRIMARY);
    let weak = Rc::downgrade(state);
    click.connect_released(move |_, n, x, y| {
        if n == 1
            && let Some(state) = weak.upgrade()
            && state.viewer.text.buffer().selection_bounds().is_none()
            && let Some(target) = state.viewer.pointer_link(x, y)
        {
            source::follow(&state, &target);
        }
    });
    panel.text.add_controller(click);
}
