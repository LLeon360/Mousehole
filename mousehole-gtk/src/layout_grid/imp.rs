use std::cell::Cell;
use std::sync::OnceLock;

use adw::subclass::prelude::*;
use gtk::glib::subclass::Signal;
use gtk::glib::{clone, subclass::InitializingObject};
use gtk::prelude::*;
use gtk::{CompositeTemplate, gdk, glib};

use mousehole_ipc::{ClientHandle, Position};

use crate::layout::{self, LayoutClient};

/// This computer in the middle, and every other one as a chip at the screen edge that
/// leads to it. A chip is moved by dragging it, by clicking it and then an edge, or by
/// pressing an arrow key. That emits `place-client(handle, edge)`, where `edge` is an
/// index into [`layout::EDGES`]; the chip itself moves when the window calls
/// `set_clients` with the new position.
#[derive(CompositeTemplate, Default)]
#[template(resource = "/dev/leonliu/Mousehole/layout_grid.ui")]
pub struct LayoutGrid {
    #[template_child]
    pub left_edge: TemplateChild<gtk::Box>,
    #[template_child]
    pub right_edge: TemplateChild<gtk::Box>,
    #[template_child]
    pub top_edge: TemplateChild<gtk::Box>,
    #[template_child]
    pub bottom_edge: TemplateChild<gtk::Box>,
    #[template_child]
    pub own_shortcut: TemplateChild<gtk::Label>,
    /// The chip that was clicked and goes to the edge that is clicked next.
    selected: Cell<Option<ClientHandle>>,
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
        for (idx, edge) in self.edge_boxes().into_iter().enumerate() {
            let idx = idx as u32;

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
                    this.place(handle, idx);
                    true
                }
            ));
            edge.add_controller(drop_target);

            let click = gtk::GestureClick::new();
            click.connect_released(clone!(
                #[weak(rename_to = this)]
                self,
                move |_, _, _, _| this.place_selected(idx)
            ));
            edge.add_controller(click);

            let activate = gtk::CallbackAction::new(clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    this.place_selected(idx);
                    glib::Propagation::Stop
                }
            ));
            let shortcuts = gtk::ShortcutController::new();
            shortcuts.set_scope(gtk::ShortcutScope::Local);
            for trigger in ["Return", "KP_Enter", "space"] {
                shortcuts.add_shortcut(gtk::Shortcut::new(
                    gtk::ShortcutTrigger::parse_string(trigger),
                    Some(activate.clone()),
                ));
            }
            edge.add_controller(shortcuts);
        }
    }

    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("place-client")
                    .param_types([u64::static_type(), u32::static_type()])
                    .build(),
            ]
        })
    }
}

impl WidgetImpl for LayoutGrid {}
impl BinImpl for LayoutGrid {}

impl LayoutGrid {
    /// In the order of [`layout::EDGES`].
    fn edge_boxes(&self) -> [gtk::Box; 4] {
        [
            self.left_edge.get(),
            self.right_edge.get(),
            self.top_edge.get(),
            self.bottom_edge.get(),
        ]
    }

    fn place_selected(&self, idx: u32) {
        if let Some(handle) = self.selected.get() {
            self.clear_selection();
            self.place(handle, idx);
        }
    }

    fn place(&self, handle: ClientHandle, idx: u32) {
        self.obj()
            .emit_by_name::<()>("place-client", &[&handle, &idx]);
    }

    fn clear_selection(&self) {
        self.selected.set(None);
        for edge in self.edge_boxes() {
            let mut child = edge.first_child();
            while let Some(widget) = child {
                widget.remove_css_class("selected");
                child = widget.next_sibling();
            }
        }
    }

    pub(super) fn set_clients(&self, clients: &[LayoutClient]) {
        self.selected.set(None);
        let edge_boxes = self.edge_boxes();
        for edge in &edge_boxes {
            while let Some(child) = edge.first_child() {
                edge.remove(&child);
            }
        }

        for (edge, clients) in edge_boxes.iter().zip(layout::bucket_by_edge(clients)) {
            for client in &clients {
                edge.append(&self.build_chip(client));
            }
        }
    }

    fn build_chip(&self, client: &LayoutClient) -> gtk::Button {
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&gtk::Label::new(Some(&client.label)));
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
            .tooltip_text(
                "Drag to an edge, or click and then click an edge. With the keyboard, \
                 press an arrow key.",
            )
            .build();
        if !client.connected {
            chip.add_css_class("offline");
            chip.set_tooltip_text(Some(
                "Not connected now. Drag to an edge, or click and then click an edge. With the \
                 keyboard, press an arrow key.",
            ));
        }

        let handle = client.handle;

        // Arrow keys place a chip without first moving the focus to an edge box, which may not
        // be reachable with Tab while it is empty.
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Local);
        for (trigger, pos) in [
            ("Left", Position::Left),
            ("Right", Position::Right),
            ("Up", Position::Top),
            ("Down", Position::Bottom),
        ] {
            let idx = layout::index_of_position(pos);
            let action = gtk::CallbackAction::new(clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    this.clear_selection();
                    this.place(handle, idx);
                    glib::Propagation::Stop
                }
            ));
            shortcuts.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(trigger),
                Some(action),
            ));
        }
        chip.add_controller(shortcuts);

        let drag = gtk::DragSource::new();
        drag.set_actions(gdk::DragAction::MOVE);
        drag.connect_prepare(move |_, _, _| {
            Some(gdk::ContentProvider::for_value(&handle.to_value()))
        });
        chip.add_controller(drag);

        chip.connect_clicked(clone!(
            #[weak(rename_to = this)]
            self,
            #[weak]
            chip,
            move |_| {
                let was_selected = this.selected.get() == Some(handle);
                this.clear_selection();
                if !was_selected {
                    this.selected.set(Some(handle));
                    chip.add_css_class("selected");
                }
            }
        ));

        chip
    }
}
