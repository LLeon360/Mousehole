use std::cell::{Cell, RefCell};
use std::sync::OnceLock;

use adw::subclass::prelude::*;
use gtk::glib::subclass::Signal;
use gtk::glib::{clone, subclass::InitializingObject};
use gtk::prelude::*;
use gtk::{CompositeTemplate, gdk, glib, pango};

use mousehole_ipc::{ClientHandle, Position, Slot};

use crate::{
    layout::{Arrangement, LayoutClient, THIS_COMPUTER},
    prefs,
};

/// Every computer as a chip in a grid of screens, with this one among them. A chip is moved by
/// dragging it, by clicking it and then a slot, or by pressing an arrow key. That emits
/// `place-client(handle, x, y)`, with [`THIS_COMPUTER`] as the handle for this computer; the chip
/// itself moves when the window calls `set_arrangement` with the new slot.
#[derive(CompositeTemplate, Default)]
#[template(resource = "/dev/leonliu/Mousehole/layout_grid.ui")]
pub struct LayoutGrid {
    #[template_child]
    pub grid: TemplateChild<gtk::Grid>,
    #[template_child]
    pub this_computer: TemplateChild<gtk::Box>,
    #[template_child]
    pub own_shortcut: TemplateChild<gtk::Label>,
    #[template_child]
    pub larger: TemplateChild<gtk::CheckButton>,
    arrangement: RefCell<Arrangement>,
    /// what can have the focus, to give it back after the grid was built anew
    focusable: RefCell<Vec<(Item, gtk::Widget)>>,
    /// The computer that was clicked and goes to the slot that is clicked next.
    selected: Cell<Option<ClientHandle>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Item {
    Computer(ClientHandle),
    Slot(Slot),
}

#[glib::object_subclass]
impl ObjectSubclass for LayoutGrid {
    const NAME: &'static str = "LayoutGrid";
    type Type = super::LayoutGrid;
    type ParentType = adw::Bin;

    fn class_init(klass: &mut Self::Class) {
        klass.bind_template();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

impl ObjectImpl for LayoutGrid {
    fn constructed(&self) {
        self.parent_constructed();
        self.larger.set_active(prefs::larger_layout_enabled());
        self.larger.connect_toggled(clone!(
            #[weak(rename_to = this)]
            self,
            move |larger| {
                prefs::set_larger_layout_enabled(larger.is_active());
                this.build();
            }
        ));
        self.setup_this_computer();
        self.build();
    }

    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("place-client")
                    .param_types([u64::static_type(), i32::static_type(), i32::static_type()])
                    .build(),
            ]
        })
    }
}

impl WidgetImpl for LayoutGrid {}
impl BinImpl for LayoutGrid {}

impl LayoutGrid {
    pub(super) fn set_arrangement(&self, arrangement: Arrangement) {
        // most updates change nothing here, and building would lose a selection
        if *self.arrangement.borrow() == arrangement {
            return;
        }
        self.arrangement.replace(arrangement);
        self.build();
    }

    fn place(&self, handle: ClientHandle, slot: Slot) {
        // the selection stays, so that another slot can be clicked
        if !self.arrangement.borrow().accepts(handle, slot) {
            return;
        }
        self.clear_selection();
        let (x, y) = (i32::from(slot.x), i32::from(slot.y));
        self.obj()
            .emit_by_name::<()>("place-client", &[&handle, &x, &y]);
    }

    fn place_selected(&self, slot: Slot) {
        if let Some(handle) = self.selected.get() {
            self.place(handle, slot);
        }
    }

    fn clear_selection(&self) {
        self.selected.set(None);
        for (item, widget) in &*self.focusable.borrow() {
            if matches!(item, Item::Computer(_)) {
                widget.remove_css_class("selected");
            }
        }
    }

    fn toggle_selection(&self, handle: ClientHandle, widget: &gtk::Widget) {
        let was_selected = self.selected.get() == Some(handle);
        self.clear_selection();
        if !was_selected {
            self.selected.set(Some(handle));
            widget.add_css_class("selected");
        }
    }

    fn move_by_key(&self, handle: ClientHandle, direction: Position) {
        let target =
            self.arrangement
                .borrow()
                .arrow_target(handle, direction, self.larger.is_active());
        if let Some(slot) = target {
            self.place(handle, slot);
        }
    }

    /// Arrow keys move a computer without first moving the focus to a slot.
    fn add_arrow_keys(&self, widget: &impl IsA<gtk::Widget>, handle: ClientHandle) {
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Local);
        for (trigger, direction) in [
            ("Left", Position::Left),
            ("Right", Position::Right),
            ("Up", Position::Top),
            ("Down", Position::Bottom),
        ] {
            let action = gtk::CallbackAction::new(clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    // without a shared map, the arrow keys keep their meaning on this computer
                    if handle == THIS_COMPUTER && !this.arrangement.borrow().shared {
                        return glib::Propagation::Proceed;
                    }
                    this.move_by_key(handle, direction);
                    glib::Propagation::Stop
                }
            ));
            shortcuts.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(action),
            ));
        }
        widget.add_controller(shortcuts);
    }

    fn add_activation(widget: &impl IsA<gtk::Widget>, activate: impl Fn() + Clone + 'static) {
        let action = gtk::CallbackAction::new(move |_, _| {
            activate();
            glib::Propagation::Stop
        });
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Local);
        for trigger in ["Return", "KP_Enter", "space"] {
            shortcuts.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(action.clone()),
            ));
        }
        widget.add_controller(shortcuts);
    }

    /// The card of this computer can be moved like a chip while the map is shared.
    fn setup_this_computer(&self) {
        let card = self.this_computer.get();
        self.add_arrow_keys(&card, THIS_COMPUTER);
        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::MOVE);
        drag.connect_prepare(clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            None,
            move |_, _, _| {
                let shared = this.arrangement.borrow().shared;
                shared.then(|| gdk::ContentProvider::for_value(&THIS_COMPUTER.to_value()))
            }
        ));
        card.add_controller(drag);

        // a click selects it, or moves the selected computer here
        let activate = clone!(
            #[weak(rename_to = this)]
            self,
            move || {
                let (shared, slot) = {
                    let a = this.arrangement.borrow();
                    (a.shared, a.this)
                };
                if !shared {
                    return;
                }
                match this.selected.get() {
                    Some(handle) if handle != THIS_COMPUTER => this.place(handle, slot),
                    _ => {
                        let card = this.this_computer.get().upcast();
                        this.toggle_selection(THIS_COMPUTER, &card);
                    }
                }
            }
        );
        Self::add_activation(&card, activate.clone());
        let click = gtk::GestureClick::new();
        click.connect_released(move |_, _, _, _| activate());
        card.add_controller(click);

        let drop_target = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::MOVE);
        drop_target.connect_drop(clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let (shared, slot) = {
                    let a = this.arrangement.borrow();
                    (a.shared, a.this)
                };
                let Ok(handle) = value.get::<ClientHandle>() else {
                    return false;
                };
                if shared {
                    this.place(handle, slot);
                }
                shared
            }
        ));
        card.add_controller(drop_target);
    }

    fn build(&self) {
        let arrangement = self.arrangement.borrow().clone();
        let focused = self
            .focusable
            .borrow()
            .iter()
            .find(|(_, widget)| widget.is_focus())
            .map(|&(item, _)| item);
        self.selected.set(None);
        let mut focusable = vec![];
        // the card moves to another box, which it can only do once it is out of the old one
        let card = self.this_computer.get();
        if let Some(parent) = card.parent().and_downcast::<gtk::Box>() {
            parent.remove(&card);
        }
        while let Some(child) = self.grid.first_child() {
            self.grid.remove(&child);
        }

        let cells = arrangement.cells(self.larger.is_active());
        let min_x = cells.iter().map(|s| s.x).min().unwrap_or(0);
        let max_x = cells.iter().map(|s| s.x).max().unwrap_or(0);
        let min_y = cells.iter().map(|s| s.y).min().unwrap_or(0);
        let max_y = cells.iter().map(|s| s.y).max().unwrap_or(0);
        // more than three by three needs smaller chips
        let large = max_x - min_x > 2 || max_y - min_y > 2;
        if large {
            self.grid.add_css_class("compact");
        } else {
            self.grid.remove_css_class("compact");
        }
        let attach = |widget: &gtk::Box, slot: Slot| {
            let (column, row) = (i32::from(slot.x - min_x), i32::from(slot.y - min_y));
            self.grid.attach(widget, column, row, 1, 1);
        };
        let add_chips = |into: &gtk::Box, slot: Slot, focusable: &mut Vec<_>| {
            for client in arrangement.clients.iter().filter(|c| c.slot == slot) {
                let chip = self.build_chip(&arrangement, client, large);
                focusable.push((Item::Computer(client.handle), chip.clone().upcast()));
                into.append(&chip);
            }
        };

        for slot in cells.into_iter().filter(|&s| s != arrangement.this) {
            let cell = self.build_cell(&arrangement, slot);
            focusable.push((Item::Slot(slot), cell.clone().upcast()));
            add_chips(&cell, slot, &mut focusable);
            attach(&cell, slot);
        }

        card.remove_css_class("selected");
        card.set_focusable(arrangement.shared);
        card.set_tooltip_text(arrangement.shared.then_some(
            "Drag to another slot, or click and then click a slot. With the keyboard, press \
             an arrow key.",
        ));
        focusable.push((Item::Computer(THIS_COMPUTER), card.clone().upcast()));
        let center = gtk::Box::new(gtk::Orientation::Vertical, 4);
        center.append(&card);
        // a client can be in the same slot after moves on computers that were apart
        add_chips(&center, arrangement.this, &mut focusable);
        attach(&center, arrangement.this);

        self.focusable.replace(focusable);
        let widget = focused.and_then(|item| {
            let focusable = self.focusable.borrow();
            focusable
                .iter()
                .find(|(i, _)| *i == item)
                .map(|(_, w)| w.clone())
        });
        if let Some(widget) = widget {
            widget.grab_focus();
        }
    }

    fn build_cell(&self, arrangement: &Arrangement, slot: Slot) -> gtk::Box {
        let description = arrangement.describe(slot);
        let cell = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .focusable(true)
            .css_classes(["layout-edge"])
            .tooltip_text(&description)
            .build();
        cell.update_property(&[gtk::accessible::Property::Label(&format!(
            "{description}. Drag a computer here, or select one and press Enter."
        ))]);

        let drop_target = gtk::DropTarget::new(u64::static_type(), gdk::DragAction::MOVE);
        drop_target.connect_drop(clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            false,
            move |_, value, _, _| {
                let Ok(handle) = value.get::<ClientHandle>() else {
                    return false;
                };
                this.place(handle, slot);
                true
            }
        ));
        // shows while dragging that the computer cannot be dropped here
        drop_target.set_preload(true);
        drop_target.connect_motion(clone!(
            #[weak(rename_to = this)]
            self,
            #[upgrade_or]
            gdk::DragAction::empty(),
            move |target, _, _| {
                let handle = target.value().and_then(|v| v.get::<ClientHandle>().ok());
                match handle {
                    Some(handle) if !this.arrangement.borrow().accepts(handle, slot) => {
                        gdk::DragAction::empty()
                    }
                    _ => gdk::DragAction::MOVE,
                }
            }
        ));
        cell.add_controller(drop_target);

        let click = gtk::GestureClick::new();
        click.connect_released(clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _, _, _| this.place_selected(slot)
        ));
        cell.add_controller(click);

        Self::add_activation(
            &cell,
            clone!(
                #[weak(rename_to = this)]
                self,
                move || this.place_selected(slot)
            ),
        );
        cell
    }

    fn build_chip(
        &self,
        arrangement: &Arrangement,
        client: &LayoutClient,
        large: bool,
    ) -> gtk::Button {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let name = gtk::Label::new(Some(&client.label));
        if large {
            name.set_ellipsize(pango::EllipsizeMode::End);
            name.set_max_width_chars(10);
        }
        content.append(&name);
        if let Some(shortcut) = &client.shortcut {
            let label = gtk::Label::builder()
                .label(shortcut)
                .css_classes(["caption", "dim-label"])
                .build();
            content.append(&label);
        }
        let chip = gtk::Button::builder()
            .child(&content)
            .css_classes(["layout-chip", "pill"])
            .build();

        let mut hint = format!("{}: {}.\n", client.label, arrangement.describe(client.slot));
        if !client.connected {
            chip.add_css_class("offline");
            hint.push_str("Not connected now.\n");
        }
        if !arrangement.reachable(client.handle) {
            chip.add_css_class("unreachable");
            hint.push_str(
                "The mouse cannot get there, because no computer leads to it. Move it next to \
                 another one.\n",
            );
        }
        hint.push_str(
            "Drag to another slot, or click and then click a slot. With the keyboard, press an \
             arrow key.",
        );
        chip.set_tooltip_text(Some(&hint));
        chip.update_property(&[gtk::accessible::Property::Description(&hint)]);

        let handle = client.handle;
        self.add_arrow_keys(&chip, handle);

        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::MOVE);
        drag.connect_prepare(move |_, _, _| {
            Some(gdk::ContentProvider::for_value(&handle.to_value()))
        });
        chip.add_controller(drag);

        chip.connect_clicked(clone!(
            #[weak(rename_to = this)]
            self,
            move |chip| this.toggle_selection(handle, chip.upcast_ref())
        ));

        chip
    }
}
