use std::cell::RefCell;
use std::sync::OnceLock;

use adw::subclass::prelude::*;
use gtk::glib::subclass::Signal;
use gtk::glib::{clone, subclass::InitializingObject};
use gtk::prelude::*;
use gtk::{CompositeTemplate, gdk, glib};

use mousehole_ipc::ClientHandle;

use crate::layout::{self, LayoutClient};

/// Spatial arrangement widget: the local machine in the centre with each
/// connected peer shown as a chip on the edge it crosses to. Placing a chip on
/// an edge (by drag, or by selecting it then clicking an edge) fires
/// `place-client(handle, pos_idx)`, which `Window` turns into the same
/// `FrontendRequest::UpdatePosition` the old dropdown sent — so the daemon-side
/// crossing/reciprocal logic is untouched.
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
    /// Chip currently armed by a click, awaiting an edge click (the
    /// pointer-free, keyboard-friendly alternative to dragging).
    pub selected: RefCell<Option<ClientHandle>>,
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
        // Wire each edge box as a drop target for a client handle, and let a
        // background click OR keyboard activation on the box drop a
        // previously-selected chip there. The edge boxes are focusable
        // (see layout_grid.ui) so the whole "arm a chip, place it on an edge"
        // flow works without a pointer.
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
                move |_, _, _, _| this.commit_armed(idx)
            ));
            edge.add_controller(click);

            // Keyboard commit path: Enter/Space on a focused edge drops the
            // armed chip, so placement is fully operable without a pointer.
            let activate = gtk::CallbackAction::new(clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    this.commit_armed(idx);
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
    /// The four edge boxes in canonical [`EDGES`] order.
    fn edge_boxes(&self) -> [gtk::Box; 4] {
        [
            self.left_edge.get(),
            self.right_edge.get(),
            self.top_edge.get(),
            self.bottom_edge.get(),
        ]
    }

    /// Drop the currently-armed chip (if any) onto the edge at `idx`. Shared by
    /// the edge's pointer click and its keyboard activation.
    fn commit_armed(&self, idx: u32) {
        let selected = self.selected.borrow_mut().take();
        if let Some(handle) = selected {
            self.clear_selection_styles();
            self.place(handle, idx);
        }
    }

    /// Emit the placement request for `handle` onto the edge at `idx`.
    fn place(&self, handle: ClientHandle, idx: u32) {
        self.obj()
            .emit_by_name::<()>("place-client", &[&handle, &idx]);
    }

    fn clear_selection_styles(&self) {
        for edge in self.edge_boxes() {
            let mut child = edge.first_child();
            while let Some(widget) = child {
                widget.remove_css_class("selected");
                child = widget.next_sibling();
            }
        }
    }

    /// Rebuild the chips to reflect `clients`, bucketing each onto its current
    /// edge (preserving list order when several share an edge).
    pub(super) fn set_clients(&self, clients: &[LayoutClient]) {
        self.selected.replace(None);
        let edge_boxes = self.edge_boxes();
        for edge in &edge_boxes {
            while let Some(child) = edge.first_child() {
                edge.remove(&child);
            }
        }

        let buckets = layout::bucket_by_edge(clients);
        for (idx, bucket) in buckets.iter().enumerate() {
            let edge = &edge_boxes[idx];
            for client in bucket {
                edge.append(&self.build_chip(client));
            }
        }
    }

    /// A single draggable/selectable peer chip.
    fn build_chip(&self, client: &LayoutClient) -> gtk::Button {
        let chip = gtk::Button::builder()
            .label(&client.label)
            .css_classes(["layout-chip", "pill"])
            .tooltip_text(
                "Drag onto an edge, or click to select then click an edge. With the chip \
                 focused you can also press an arrow key (←/→/↑/↓) to send it to that edge.",
            )
            .build();

        let handle = client.handle;

        // Keyboard placement: with a chip focused, an arrow key sends it to the
        // matching edge. This is the primary pointer-free path — it doesn't
        // depend on the (empty) edge boxes being reachable by Tab.
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Local);
        for (trigger, idx) in [
            (
                "Left",
                layout::index_of_position(mousehole_ipc::Position::Left),
            ),
            (
                "Right",
                layout::index_of_position(mousehole_ipc::Position::Right),
            ),
            (
                "Up",
                layout::index_of_position(mousehole_ipc::Position::Top),
            ),
            (
                "Down",
                layout::index_of_position(mousehole_ipc::Position::Bottom),
            ),
        ] {
            let action = gtk::CallbackAction::new(clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    this.clear_selection_styles();
                    this.selected.replace(None);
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
                let already = this.selected.borrow().is_some_and(|h| h == handle);
                this.clear_selection_styles();
                if already {
                    this.selected.replace(None);
                } else {
                    this.selected.replace(Some(handle));
                    chip.add_css_class("selected");
                }
            }
        ));

        chip
    }
}
