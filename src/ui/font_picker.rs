use adw::prelude::*;
use adw::{HeaderBar, ToolbarView, Window};
use gtk::{
    Box, Button, Image, Label, ListItem, ListView, Orientation, ScrolledWindow, SearchEntry,
    SignalListItemFactory, SingleSelection,
};
use pango::prelude::FontMapExt;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::OnceLock;

/// One real installed system font face enumerated once via PangoCairo.
#[derive(Debug, Clone)]
pub struct FontFaceEntry {
    /// Human-friendly label shown in the picker and button (e.g. "Adwaita Sans ExtraBold").
    pub display_name: String,
    /// Canonical Pango descriptor saved in profiles (size-free, e.g. "Adwaita Sans Ultra-Bold",
    /// "Cantarell Bold Italic", "Bangers Regular").
    pub pango_spec: String,
    /// Font family name (e.g. "Adwaita Sans").
    pub family: String,
    /// Face style name (e.g. "ExtraBold", "Bold Italic", "Regular").
    pub face_name: String,
    /// Pre-lowercased search haystack matching display name, canonical spec, and family.
    pub search_haystack: String,
}

static SYSTEM_FONTS_CACHE: OnceLock<Vec<FontFaceEntry>> = OnceLock::new();

fn weight_sort_rank(w: pango::Weight) -> u16 {
    match w {
        pango::Weight::Thin => 100,
        pango::Weight::Ultralight => 200,
        pango::Weight::Light => 300,
        pango::Weight::Semilight => 350,
        pango::Weight::Book => 380,
        pango::Weight::Normal => 400,
        pango::Weight::Medium => 500,
        pango::Weight::Semibold => 600,
        pango::Weight::Bold => 700,
        pango::Weight::Ultrabold => 800,
        pango::Weight::Heavy => 900,
        pango::Weight::Ultraheavy => 1000,
        pango::Weight::__Unknown(v) => v.clamp(0, 1000) as u16,
        _ => 400,
    }
}

fn style_sort_rank(s: pango::Style) -> u8 {
    match s {
        pango::Style::Normal => 0,
        pango::Style::Oblique => 1,
        pango::Style::Italic => 2,
        _ => 3,
    }
}

fn build_canonical_pango_spec(family_name: &str, desc: &pango::FontDescription) -> String {
    let mut clean = desc.clone();
    clean.unset_fields(pango::FontMask::SIZE);
    let fields = clean.set_fields();
    let has_style_or_weight = fields.contains(pango::FontMask::WEIGHT)
        || fields.contains(pango::FontMask::STYLE)
        || fields.contains(pango::FontMask::STRETCH);
    let raw = clean.to_string();
    if raw.trim().is_empty() {
        format!("{family_name} Regular")
    } else if !has_style_or_weight {
        // Explicitly tag Regular so the renderer knows the user intentionally chose Regular
        // rather than a legacy profile that only saved a bare family name ("Cantarell").
        format!("{raw} Regular")
    } else {
        raw
    }
}

/// Enumerates all installed system font faces synchronously once via PangoCairo and caches them.
/// Unlike GTK4's async `GtkFontDialog`, this guarantees every installed font is visible on first open.
pub fn system_font_faces() -> &'static [FontFaceEntry] {
    SYSTEM_FONTS_CACHE.get_or_init(|| {
        let font_map = pangocairo::FontMap::default();
        let mut families = font_map.list_families();
        families.sort_by(|a, b| {
            a.name()
                .to_ascii_lowercase()
                .cmp(&b.name().to_ascii_lowercase())
        });

        let mut entries: Vec<FontFaceEntry> = Vec::with_capacity(512);
        let mut seen_specs: HashSet<String> = HashSet::new();

        for fam in families {
            let fam_name = fam.name().to_string();
            if fam_name.trim().is_empty() {
                continue;
            }
            let faces = fam.list_faces();
            let has_real_faces = faces.iter().any(|f| !f.is_synthesized());

            let mut fam_faces: Vec<(u8, u16, String, FontFaceEntry)> = Vec::new();
            for face in faces {
                // Avoid cluttering display fonts (e.g. Bangers) with synthetic bold/italic
                // duplicates when real faces exist for the family.
                if has_real_faces && face.is_synthesized() {
                    continue;
                }
                let face_name = face.face_name().to_string();
                let desc = face.describe();
                let pango_spec = build_canonical_pango_spec(&fam_name, &desc);
                let spec_key = pango_spec.to_ascii_lowercase();
                if !seen_specs.insert(spec_key) {
                    continue;
                }

                let display_name = if face_name.trim().is_empty()
                    || fam_name
                        .to_ascii_lowercase()
                        .ends_with(&face_name.to_ascii_lowercase())
                {
                    fam_name.clone()
                } else {
                    format!("{fam_name} {face_name}")
                };

                let search_haystack = format!(
                    "{} {} {}",
                    display_name.to_ascii_lowercase(),
                    pango_spec.to_ascii_lowercase(),
                    fam_name.to_ascii_lowercase()
                );

                let s_rank = style_sort_rank(desc.style());
                let w_rank = weight_sort_rank(desc.weight());
                fam_faces.push((
                    s_rank,
                    w_rank,
                    face_name.to_ascii_lowercase(),
                    FontFaceEntry {
                        display_name,
                        pango_spec,
                        family: fam_name.clone(),
                        face_name,
                        search_haystack,
                    },
                ));
            }

            fam_faces.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            entries.extend(fam_faces.into_iter().map(|(_, _, _, e)| e));
        }

        if entries.is_empty() {
            entries.push(FontFaceEntry {
                display_name: "Cantarell Bold".into(),
                pango_spec: "Cantarell Bold".into(),
                family: "Cantarell".into(),
                face_name: "Bold".into(),
                search_haystack: "cantarell bold".into(),
            });
            entries.push(FontFaceEntry {
                display_name: "Cantarell Regular".into(),
                pango_spec: "Cantarell Regular".into(),
                family: "Cantarell".into(),
                face_name: "Regular".into(),
                search_haystack: "cantarell regular".into(),
            });
        }

        entries
    })
}

/// Resolves a stored font spec (e.g. `"Cantarell"`, `"Adwaita Sans Ultra-Bold"`,
/// `"Cantarell Bold Italic"`) to a clean display label for the picker button.
pub fn display_label_for_spec(spec: &str) -> String {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return "Cantarell Bold".into();
    }
    let fonts = system_font_faces();
    if let Some(hit) = fonts
        .iter()
        .find(|f| f.pango_spec.eq_ignore_ascii_case(trimmed) || f.display_name.eq_ignore_ascii_case(trimmed))
    {
        return hit.display_name.clone();
    }
    // Legacy bare family (e.g. "Cantarell") renders Bold by default; match its Bold face if present
    let normalized = crate::core::hardware::normalize_font_spec_for_pango(trimmed);
    let target_desc = crate::core::hardware::build_pango_font_desc(&normalized, 12.0);
    let target_fam = target_desc
        .family()
        .map(|s| s.to_string())
        .unwrap_or_else(|| trimmed.to_string());
    let target_w = target_desc.weight();
    let target_s = target_desc.style();
    if let Some(hit) = fonts.iter().find(|f| {
        if !f.family.eq_ignore_ascii_case(&target_fam) {
            return false;
        }
        let d = crate::core::hardware::build_pango_font_desc(&f.pango_spec, 12.0);
        d.weight() == target_w && d.style() == target_s
    }) {
        return hit.display_name.clone();
    }
    trimmed.to_string()
}

fn find_best_match_index(fonts: &[FontFaceEntry], spec: &str) -> Option<usize> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return fonts
            .iter()
            .position(|f| f.pango_spec.eq_ignore_ascii_case("Cantarell Bold"))
            .or_else(|| fonts.iter().position(|f| f.family.eq_ignore_ascii_case("Cantarell")));
    }
    if let Some(idx) = fonts.iter().position(|f| {
        f.pango_spec.eq_ignore_ascii_case(trimmed) || f.display_name.eq_ignore_ascii_case(trimmed)
    }) {
        return Some(idx);
    }
    let target_desc = crate::core::hardware::build_pango_font_desc(trimmed, 12.0);
    let target_fam = target_desc.family().map(|s| s.to_string())?;
    let target_w = target_desc.weight();
    let target_s = target_desc.style();
    fonts
        .iter()
        .position(|f| {
            if !f.family.eq_ignore_ascii_case(&target_fam) {
                return false;
            }
            let d = crate::core::hardware::build_pango_font_desc(&f.pango_spec, 12.0);
            d.weight() == target_w && d.style() == target_s
        })
        .or_else(|| {
            fonts
                .iter()
                .position(|f| f.family.eq_ignore_ascii_case(&target_fam))
        })
}

fn apply_font_attrs(label: &Label, pango_spec: &str, size_pt: f64) {
    let mut desc = crate::core::hardware::build_pango_font_desc(pango_spec, size_pt);
    desc.set_size((size_pt * pango::SCALE as f64) as i32);
    let attrs = pango::AttrList::new();
    attrs.insert(pango::AttrFontDesc::new(&desc));
    label.set_attributes(Some(&attrs));
}

/// Opens the fast, searchable Ballista Font Picker modal backed by PangoCairo's cached font list.
pub fn open_font_picker_dialog<F: Fn(String) + 'static>(
    parent: Option<&gtk::Window>,
    dialog_title: &str,
    initial_spec: &str,
    on_selected: F,
) {
    let fonts = system_font_faces();
    let on_selected = Rc::new(on_selected);

    let win = Window::builder()
        .title(dialog_title)
        .default_width(480)
        .default_height(540)
        .modal(true)
        .resizable(true)
        .build();
    win.add_css_class("ballista-font-dialog");
    if let Some(p) = parent {
        win.set_transient_for(Some(p));
    }

    let cancel_btn = Button::with_label("Cancel");
    let select_btn = Button::with_label("Select");
    select_btn.add_css_class("suggested-action");

    let header = HeaderBar::new();
    header.set_show_start_title_buttons(false);
    header.set_show_end_title_buttons(false);
    header.pack_start(&cancel_btn);
    header.pack_end(&select_btn);

    let content = Box::new(Orientation::Vertical, 10);
    content.set_margin_top(10);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    // Search row + live font count badge
    let search_row = Box::new(Orientation::Horizontal, 8);
    let search_entry = SearchEntry::new();
    search_entry.set_placeholder_text(Some("Search font family or style (e.g. bold, italic, mono)..."));
    search_entry.set_hexpand(true);

    let count_label = Label::new(Some(&format!("{} fonts", fonts.len())));
    count_label.add_css_class("dim-label");
    count_label.add_css_class("caption");

    search_row.append(&search_entry);
    search_row.append(&count_label);
    content.append(&search_row);

    // Backing StringList holding indices into `system_font_faces()`
    let idx_strings: Vec<String> = (0..fonts.len()).map(|i| i.to_string()).collect();
    let idx_refs: Vec<&str> = idx_strings.iter().map(|s| s.as_str()).collect();
    let base_model = gtk::StringList::new(&idx_refs);

    let search_query: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let query_for_filter = search_query.clone();
    let custom_filter = gtk::CustomFilter::new(move |obj| {
        let q = query_for_filter.borrow();
        if q.is_empty() {
            return true;
        }
        let Some(so) = obj.downcast_ref::<gtk::StringObject>() else {
            return false;
        };
        let Ok(idx) = so.string().parse::<usize>() else {
            return false;
        };
        let Some(entry) = system_font_faces().get(idx) else {
            return false;
        };
        q.split_whitespace()
            .all(|tok| entry.search_haystack.contains(tok))
    });

    let filter_model = gtk::FilterListModel::new(Some(base_model), Some(custom_filter.clone()));
    let selection = SingleSelection::new(Some(filter_model.clone()));
    selection.set_autoselect(true);
    selection.set_can_unselect(false);

    let initial_idx = find_best_match_index(fonts, initial_spec).unwrap_or(0);
    selection.set_selected(initial_idx as u32);

    let factory = SignalListItemFactory::new();
    factory.connect_setup(|_, list_item| {
        let Some(li) = list_item.downcast_ref::<ListItem>() else {
            return;
        };
        let row = Box::new(Orientation::Horizontal, 8);
        row.set_margin_top(6);
        row.set_margin_bottom(6);
        row.set_margin_start(10);
        row.set_margin_end(10);

        let name_lbl = Label::new(None);
        name_lbl.set_xalign(0.0);
        name_lbl.set_hexpand(true);
        name_lbl.set_ellipsize(pango::EllipsizeMode::End);

        let meta_lbl = Label::new(None);
        meta_lbl.set_xalign(1.0);
        meta_lbl.add_css_class("dim-label");
        meta_lbl.add_css_class("caption");
        meta_lbl.set_ellipsize(pango::EllipsizeMode::End);
        meta_lbl.set_max_width_chars(22);

        row.append(&name_lbl);
        row.append(&meta_lbl);
        li.set_child(Some(&row));
    });

    factory.connect_bind(|_, list_item| {
        let Some(li) = list_item.downcast_ref::<ListItem>() else {
            return;
        };
        let Some(item) = li.item().and_downcast::<gtk::StringObject>() else {
            return;
        };
        let Ok(idx) = item.string().parse::<usize>() else {
            return;
        };
        let Some(entry) = system_font_faces().get(idx) else {
            return;
        };
        let Some(row) = li.child().and_downcast::<Box>() else {
            return;
        };
        if let Some(name_lbl) = row.first_child().and_downcast::<Label>() {
            name_lbl.set_text(&entry.display_name);
            apply_font_attrs(&name_lbl, &entry.pango_spec, 12.0);
            if let Some(meta_lbl) = name_lbl.next_sibling().and_downcast::<Label>() {
                meta_lbl.set_text(&entry.face_name);
            }
        }
    });

    let list_view = ListView::new(Some(selection.clone()), Some(factory));
    list_view.add_css_class("navigation-sidebar");

    let scroller = ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vscrollbar_policy(gtk::PolicyType::Automatic)
        .vexpand(true)
        .child(&list_view)
        .build();
    scroller.add_css_class("card");
    content.append(&scroller);

    // Bottom Live Preview Panel (Large sample + 11pt Stream Deck key scale sample)
    let preview_card = Box::new(Orientation::Vertical, 4);
    preview_card.add_css_class("card");
    preview_card.set_margin_top(2);
    let preview_inner = Box::new(Orientation::Vertical, 4);
    preview_inner.set_margin_top(10);
    preview_inner.set_margin_bottom(10);
    preview_inner.set_margin_start(12);
    preview_inner.set_margin_end(12);

    let preview_title = Label::new(Some("The quick brown fox · 12:34 · 100%"));
    preview_title.set_xalign(0.0);
    preview_title.set_ellipsize(pango::EllipsizeMode::End);

    let preview_key_sample = Label::new(Some("Key Label Preview (11 pt): Stream Deck · Mute · Play"));
    preview_key_sample.set_xalign(0.0);
    preview_key_sample.set_ellipsize(pango::EllipsizeMode::End);
    preview_key_sample.add_css_class("dim-label");

    preview_inner.append(&preview_title);
    preview_inner.append(&preview_key_sample);
    preview_card.append(&preview_inner);
    content.append(&preview_card);

    let update_preview = {
        let preview_title = preview_title.clone();
        let preview_key_sample = preview_key_sample.clone();
        let select_btn = select_btn.clone();
        move |sel: &SingleSelection| {
            let entry = sel
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .and_then(|so| so.string().parse::<usize>().ok())
                .and_then(|idx| system_font_faces().get(idx));
            if let Some(entry) = entry {
                preview_title.set_text("The quick brown fox · 12:34 · 100%");
                apply_font_attrs(&preview_title, &entry.pango_spec, 16.0);
                preview_key_sample.set_text(&format!("{} (11 pt): Stream Deck · Mute · Play", entry.display_name));
                apply_font_attrs(&preview_key_sample, &entry.pango_spec, 11.0);
                select_btn.set_sensitive(true);
            } else {
                preview_title.set_text("No matching fonts");
                preview_title.set_attributes(None);
                preview_key_sample.set_text("Try clearing or shortening your search query.");
                preview_key_sample.set_attributes(None);
                select_btn.set_sensitive(false);
            }
        }
    };
    update_preview(&selection);

    {
        let update_prev = update_preview.clone();
        selection.connect_selected_item_notify(move |sel| {
            update_prev(sel);
        });
    }

    // Search filtering
    {
        let search_query = search_query.clone();
        let custom_filter = custom_filter.clone();
        let filter_model = filter_model.clone();
        let count_label = count_label.clone();
        let selection = selection.clone();
        let update_prev = update_preview.clone();
        search_entry.connect_search_changed(move |entry| {
            let text = entry.text().trim().to_ascii_lowercase();
            *search_query.borrow_mut() = text;
            custom_filter.changed(gtk::FilterChange::Different);
            let n = filter_model.n_items();
            count_label.set_text(&format!("{n} font{}", if n == 1 { "" } else { "s" }));
            if n > 0 {
                selection.set_selected(0);
            }
            update_prev(&selection);
        });
    }

    // Commit helper
    let commit_selection = {
        let selection = selection.clone();
        let on_selected = on_selected.clone();
        let win = win.clone();
        Rc::new(move || {
            if let Some(entry) = selection
                .selected_item()
                .and_downcast::<gtk::StringObject>()
                .and_then(|so| so.string().parse::<usize>().ok())
                .and_then(|idx| system_font_faces().get(idx))
            {
                on_selected(entry.pango_spec.clone());
                win.close();
            }
        })
    };

    {
        let commit = commit_selection.clone();
        select_btn.connect_clicked(move |_| commit());
    }
    {
        let commit = commit_selection.clone();
        list_view.connect_activate(move |_, _| commit());
    }
    {
        let win_c = win.clone();
        cancel_btn.connect_clicked(move |_| win_c.close());
    }

    // Keyboard shortcuts: Escape clears search or closes; Enter confirms; Ctrl+F focuses search
    let key_ctrl = gtk::EventControllerKey::new();
    let win_k = win.clone();
    let search_k = search_entry.clone();
    let commit_k = commit_selection.clone();
    key_ctrl.connect_key_pressed(move |_, key, _, mods| {
        if key == gtk::gdk::Key::Escape {
            if !search_k.text().is_empty() {
                search_k.set_text("");
                return glib::Propagation::Stop;
            }
            win_k.close();
            return glib::Propagation::Stop;
        }
        if mods.contains(gtk::gdk::ModifierType::CONTROL_MASK)
            && matches!(key, gtk::gdk::Key::f | gtk::gdk::Key::F)
        {
            search_k.grab_focus();
            return glib::Propagation::Stop;
        }
        if matches!(key, gtk::gdk::Key::Return | gtk::gdk::Key::KP_Enter) && search_k.has_focus() {
            commit_k();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    win.add_controller(key_ctrl);

    let toolbar_view = ToolbarView::new();
    toolbar_view.add_top_bar(&header);
    toolbar_view.set_content(Some(&content));
    win.set_content(Some(&toolbar_view));

    win.present();

    // Scroll to initially selected font once mapped (compatible with all GTK 4.x versions)
    let scroller_scroll = scroller.clone();
    let total_fonts = fonts.len().max(1);
    glib::idle_add_local_once(move || {
        let vadj = scroller_scroll.vadjustment();
        let max_scroll = (vadj.upper() - vadj.page_size()).max(0.0);
        if max_scroll > 0.0 {
            let frac = (initial_idx as f64 / total_fonts as f64).clamp(0.0, 1.0);
            let target = (frac * vadj.upper() - vadj.page_size() * 0.35).clamp(0.0, max_scroll);
            vadj.set_value(target);
        }
    });
}

/// Reusable button widget that opens Ballista's fast searchable Font Picker modal
/// and displays the active font face cleanly without GTK4 `FontDialogButton` glitches.
#[derive(Clone)]
pub struct FontPickerButton {
    button: Button,
    label: Label,
    current_spec: Rc<RefCell<String>>,
    on_changed: Rc<RefCell<Option<std::boxed::Box<dyn Fn(String)>>>>,
}

impl FontPickerButton {
    pub fn new(dialog_title: &str) -> Self {
        let button = Button::new();
        button.set_hexpand(true);

        let inner = Box::new(Orientation::Horizontal, 6);
        let label = Label::new(Some("Cantarell Bold"));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        label.set_ellipsize(pango::EllipsizeMode::End);

        let arrow = Image::from_icon_name("pan-down-symbolic");
        arrow.set_pixel_size(14);
        arrow.add_css_class("dim-label");

        inner.append(&label);
        inner.append(&arrow);
        button.set_child(Some(&inner));

        let current_spec = Rc::new(RefCell::new("Cantarell Bold".to_string()));
        let on_changed: Rc<RefCell<Option<std::boxed::Box<dyn Fn(String)>>>> =
            Rc::new(RefCell::new(None));

        let title_owned = dialog_title.to_string();
        let spec_click = current_spec.clone();
        let lbl_click = label.clone();
        let cb_click = on_changed.clone();
        button.connect_clicked(move |btn| {
            let parent = btn.root().and_downcast::<gtk::Window>();
            let cur = spec_click.borrow().clone();
            let spec_set = spec_click.clone();
            let lbl_set = lbl_click.clone();
            let cb_set = cb_click.clone();
            open_font_picker_dialog(parent.as_ref(), &title_owned, &cur, move |chosen_spec| {
                *spec_set.borrow_mut() = chosen_spec.clone();
                lbl_set.set_text(&display_label_for_spec(&chosen_spec));
                if let Some(ref cb) = *cb_set.borrow() {
                    cb(chosen_spec);
                }
            });
        });

        Self {
            button,
            label,
            current_spec,
            on_changed,
        }
    }

    pub fn widget(&self) -> &Button {
        &self.button
    }

    pub fn set_font_spec(&self, spec: &str) {
        let normalized = if spec.trim().is_empty() {
            "Cantarell Bold"
        } else {
            spec.trim()
        };
        *self.current_spec.borrow_mut() = normalized.to_string();
        self.label.set_text(&display_label_for_spec(normalized));
    }

    pub fn set_sensitive(&self, sensitive: bool) {
        self.button.set_sensitive(sensitive);
    }

    pub fn set_tooltip_text(&self, tip: Option<&str>) {
        self.button.set_tooltip_text(tip);
    }

    pub fn connect_font_changed<F: Fn(String) + 'static>(&self, f: F) {
        *self.on_changed.borrow_mut() = Some(std::boxed::Box::new(f));
    }
}
