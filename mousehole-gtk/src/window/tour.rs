//! The guided tour: a dimmed layer over the real window that outlines one widget at a time
//! and puts a card with the explanation next to it. What the steps are and when they end is in
//! `crate::tour`. This file only draws them.
//!
//! The layer does not take mouse input. The user can press Pair or drag a computer while the
//! tour points at it, and the tour moves on when the window reports the result.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::{gdk, gio, glib};

use super::Window;
use crate::client_row::ClientRow;
use crate::tour::{self, Area, Snapshot, StepId};

const CARD_WIDTH: i32 = 340;
/// Space between the outline and the highlighted widget.
const RING_PAD: f64 = 6.0;

thread_local! {
    /// The tour that is running. There is one window, so there is at most one tour.
    static ACTIVE: RefCell<Option<Rc<Tour>>> = const { RefCell::new(None) };
}

struct StepText {
    title: &'static str,
    body: &'static str,
}

fn text(step: StepId) -> StepText {
    match step {
        StepId::Pair => StepText {
            title: "Find the other computer",
            body: "Open Mousehole on the other computer too. When it appears under Nearby \
                   computers, choose Pair next to it. If it does not appear, add it under \
                   Connections with its hostname.",
        },
        StepId::ConfirmCode => StepText {
            title: "Check that the codes match",
            body: "This computer shows a 6-digit code, and the other one asks you to pick the \
                   same code from a list. If none match, choose None of these match. Once you \
                   confirm, both computers authorize each other.",
        },
        StepId::Connections => StepText {
            title: "Read the status of each computer",
            body: "Ready means it takes mouse and keyboard input. \u{201c}Connected, but it will \
                   not take input\u{201d} means only the link works, and the other computer \
                   refuses input, for example because Accessibility is off on a Mac. Offline \
                   means it cannot be reached. Turn on the switch to use a computer.",
        },
        StepId::Arrangement => StepText {
            title: "Arrange the screens",
            body: "Drag the computer to the edge of your screen where it sits, for example the \
                   right edge if it stands to your right. The other computer takes over the \
                   same arrangement automatically.",
        },
        StepId::Accessibility => StepText {
            title: "Allow Accessibility on this Mac",
            body: "macOS only lets Mousehole control the mouse and keyboard after you turn it \
                   on under Privacy & Security > Accessibility. Do this on every Mac you use \
                   with Mousehole.",
        },
        StepId::Finish => StepText {
            title: "Try it",
            body: "Move the mouse to the screen edge where you placed the other computer. The \
                   pointer should appear there. Move it back across the same edge to return. \
                   You can take this tour again from the main menu.",
        },
    }
}

struct State {
    index: usize,
    at_start: Snapshot,
    target: Option<gtk::Widget>,
}

struct Tour {
    window: glib::WeakRef<Window>,
    overlay: gtk::Overlay,
    content: gtk::Widget,
    ring: gtk::Box,
    scrim: gtk::Box,
    card: gtk::Box,
    counter: gtk::Label,
    title: gtk::Label,
    body: gtk::Label,
    extra: gtk::Button,
    back: gtk::Button,
    next: gtk::Button,
    keys: gtk::EventControllerKey,
    poll: RefCell<Option<glib::SourceId>>,
    steps: Vec<StepId>,
    state: RefCell<State>,
    finished: Cell<bool>,
}

impl Window {
    /// Add the "Take the tour" action, and start the tour by itself the first time the window
    /// is shown.
    pub(super) fn setup_tour(&self) {
        let action = gio::SimpleAction::new("take-tour", None);
        action.connect_activate(clone!(
            #[weak(rename_to = window)]
            self,
            move |_, _| window.start_tour()
        ));
        self.add_action(&action);

        let started = Cell::new(false);
        self.connect_map(move |window| {
            // The window is mapped again whenever it is shown after being hidden.
            if started.replace(true) || tour::already_seen() {
                return;
            }
            // Wait for the first layout, so that the outline finds its widget.
            glib::timeout_add_local_once(
                Duration::from_millis(800),
                clone!(
                    #[weak]
                    window,
                    move || window.start_tour()
                ),
            );
        });
    }

    fn start_tour(&self) {
        if ACTIVE.with_borrow(Option::is_some) {
            return;
        }
        tour::mark_seen();
        let tour = Tour::new(self);
        ACTIVE.with_borrow_mut(|active| *active = Some(tour.clone()));
        tour.show(0);
    }

    /// What the tour waits for.
    fn tour_snapshot(&self) -> Snapshot {
        let imp = self.imp();
        let mut ready = 0;
        let mut child = imp.client_list.first_child();
        while let Some(widget) = child {
            if let Some(row) = widget.downcast_ref::<ClientRow>() {
                ready += usize::from(row.controllable() == Some(true));
            }
            child = widget.next_sibling();
        }
        Snapshot {
            pairing_dialog_open: imp.pairing_dialog.borrow().is_some(),
            authorized: imp
                .authorized
                .borrow()
                .as_ref()
                .map_or(0, |store| store.n_items() as usize),
            ready,
            accessibility_granted: accessibility_granted(),
        }
    }

    /// The widget to outline for this step. `None` is a step about something that is not in
    /// this window, or a widget that is not on screen.
    fn tour_target(&self, step: StepId) -> Option<gtk::Widget> {
        let imp = self.imp();
        let group = |inner: &gtk::Widget| inner.ancestor(adw::PreferencesGroup::static_type());
        let target = match step {
            StepId::Pair => group(imp.discovered_list.upcast_ref()),
            // The first computer's row holds its status line. Without one, the list shows what
            // to do first.
            StepId::Connections => imp
                .client_list
                .row_at_index(0)
                .map(|row| row.upcast())
                .or_else(|| group(imp.client_list.upcast_ref())),
            StepId::Arrangement => Some(imp.layout_group.get().upcast()),
            StepId::ConfirmCode | StepId::Accessibility | StepId::Finish => None,
        };
        target.filter(|widget| widget.is_mapped())
    }

    /// Whether a step can be shown now. Steps with a widget need it on screen, and the
    /// arrangement and the permission only make sense in some states.
    fn tour_step_available(&self, step: StepId) -> bool {
        match step {
            StepId::Pair => self.tour_target(step).is_some(),
            StepId::Arrangement => {
                self.imp()
                    .clients
                    .borrow()
                    .as_ref()
                    .is_some_and(|c| c.n_items() > 0)
                    && self.tour_target(step).is_some()
            }
            StepId::Accessibility => !accessibility_granted(),
            StepId::ConfirmCode | StepId::Connections | StepId::Finish => true,
        }
    }
}

fn accessibility_granted() -> bool {
    #[cfg(target_os = "macos")]
    {
        crate::macos_privacy::accessibility_granted()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

fn open_accessibility_settings() {
    #[cfg(target_os = "macos")]
    crate::macos_privacy::open_accessibility_settings();
}

impl Tour {
    fn new(window: &Window) -> Rc<Self> {
        let content = window.content().expect("the window has content");
        let overlay = gtk::Overlay::new();
        window.set_content(None::<&gtk::Widget>);
        overlay.set_child(Some(&content));
        window.set_content(Some(&overlay));

        let scrim = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scrim.add_css_class("tour-scrim");
        scrim.set_can_target(false);
        let ring = gtk::Box::new(gtk::Orientation::Vertical, 0);
        ring.add_css_class("tour-ring");
        ring.set_can_target(false);
        ring.set_can_focus(false);

        let counter = gtk::Label::builder().xalign(0.0).build();
        counter.add_css_class("caption");
        counter.add_css_class("dim-label");
        let title = gtk::Label::builder().xalign(0.0).wrap(true).build();
        title.add_css_class("title-4");
        let body = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(40)
            .build();
        let extra = gtk::Button::with_label("Open Accessibility settings");
        extra.set_halign(gtk::Align::Start);
        extra.connect_clicked(|_| open_accessibility_settings());
        let skip = gtk::Button::with_label("Skip");
        skip.add_css_class("flat");
        skip.set_tooltip_text(Some("Close the tour (Esc)"));
        let back = gtk::Button::with_label("Back");
        let next = gtk::Button::with_label("Next");
        next.add_css_class("suggested-action");
        next.set_tooltip_text(Some("Enter"));

        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        buttons.append(&skip);
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        buttons.append(&spacer);
        buttons.append(&back);
        buttons.append(&next);

        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        card.add_css_class("card");
        card.add_css_class("tour-card");
        card.set_width_request(CARD_WIDTH);
        for widget in [
            counter.upcast_ref::<gtk::Widget>(),
            title.upcast_ref(),
            body.upcast_ref(),
            extra.upcast_ref(),
            buttons.upcast_ref(),
        ] {
            card.append(widget);
        }

        overlay.add_overlay(&scrim);
        overlay.add_overlay(&ring);
        overlay.add_overlay(&card);

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        window.add_controller(keys.clone());

        let tour = Rc::new(Self {
            window: window.downgrade(),
            overlay,
            content,
            ring,
            scrim,
            card,
            counter,
            title,
            body,
            extra,
            back,
            next,
            keys,
            poll: RefCell::new(None),
            steps: tour::steps_for(cfg!(target_os = "macos")),
            state: RefCell::new(State {
                index: 0,
                at_start: Snapshot::default(),
                target: None,
            }),
            finished: Cell::new(false),
        });
        tour.connect(&skip);
        tour
    }

    fn connect(self: &Rc<Self>, skip: &gtk::Button) {
        let weak = Rc::downgrade(self);
        skip.connect_clicked(clone!(
            #[strong]
            weak,
            move |_| {
                if let Some(tour) = weak.upgrade() {
                    tour.finish();
                }
            }
        ));
        self.back.connect_clicked(clone!(
            #[strong]
            weak,
            move |_| {
                if let Some(tour) = weak.upgrade() {
                    tour.go(false);
                }
            }
        ));
        self.next.connect_clicked(clone!(
            #[strong]
            weak,
            move |_| {
                if let Some(tour) = weak.upgrade() {
                    tour.go(true);
                }
            }
        ));

        self.keys.connect_key_pressed(clone!(
            #[strong]
            weak,
            move |_, key, _, _| {
                let Some(tour) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                match key {
                    gdk::Key::Escape => {
                        tour.finish();
                        glib::Propagation::Stop
                    }
                    gdk::Key::Return | gdk::Key::KP_Enter if tour.enter_means_next() => {
                        tour.go(true);
                        glib::Propagation::Stop
                    }
                    _ => glib::Propagation::Proceed,
                }
            }
        ));

        let get_position = clone!(
            #[strong]
            weak,
            move |_: &gtk::Overlay, child: &gtk::Widget| weak.upgrade()?.child_position(child)
        );
        self.overlay.connect_get_child_position(get_position);

        let source = glib::timeout_add_local(
            Duration::from_millis(500),
            clone!(
                #[strong]
                weak,
                move || match weak.upgrade() {
                    Some(tour) if !tour.finished.get() => {
                        tour.poll_window();
                        glib::ControlFlow::Continue
                    }
                    _ => glib::ControlFlow::Break,
                }
            ),
        );
        self.poll.replace(Some(source));
    }

    /// Enter goes to the next step, except where it has its own meaning: on the card's other
    /// buttons it presses them, and in a text field it ends the entry.
    fn enter_means_next(&self) -> bool {
        let Some(window) = self.window.upgrade() else {
            return false;
        };
        let focus = gtk::prelude::RootExt::focus(&window);
        match focus {
            Some(widget) => {
                let other_button =
                    widget.is::<gtk::Button>() && widget != *self.next.upcast_ref::<gtk::Widget>();
                !(widget.is::<gtk::Editable>() || other_button)
            }
            None => true,
        }
    }

    /// Check what the window reports, and move on if the step is done.
    fn poll_window(self: &Rc<Self>) {
        let Some(window) = self.window.upgrade() else {
            self.finish();
            return;
        };
        let (step, at_start) = {
            let state = self.state.borrow();
            (self.steps[state.index], state.at_start)
        };
        if tour::done_by_itself(step, &at_start, &window.tour_snapshot()) {
            self.go(true);
            return;
        }
        // The target may have moved or left the screen since the last layout.
        self.overlay.queue_allocate();
    }

    fn go(self: &Rc<Self>, forward: bool) {
        let Some(window) = self.window.upgrade() else {
            self.finish();
            return;
        };
        let from = self.state.borrow().index;
        match tour::next_available(&self.steps, from, forward, |s| {
            window.tour_step_available(s)
        }) {
            Some(index) => self.show(index),
            // Past the last step the tour is over. Before the first one there is nothing to do.
            None if forward => self.finish(),
            None => {}
        }
    }

    fn show(self: &Rc<Self>, index: usize) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let step = self.steps[index];
        // Every step with a widget is on the Connections page.
        let imp = window.imp();
        imp.main_stack.set_visible_child_name("connections");
        if let Some(first) = imp.sidebar_list.row_at_index(0) {
            imp.sidebar_list.select_row(Some(&first));
        }

        let target = window.tour_target(step);
        {
            let mut state = self.state.borrow_mut();
            state.index = index;
            state.at_start = window.tour_snapshot();
            state.target = target.clone();
        }

        let StepText { title, body } = text(step);
        self.counter
            .set_label(&format!("Step {} of {}", index + 1, self.steps.len()));
        self.title.set_label(title);
        self.body.set_label(body);
        let is_last = index + 1 == self.steps.len();
        self.next.set_label(if is_last { "Done" } else { "Next" });
        self.back.set_sensitive(
            tour::next_available(&self.steps, index, false, |s| window.tour_step_available(s))
                .is_some(),
        );
        self.extra
            .set_visible(step == StepId::Accessibility && cfg!(target_os = "macos"));
        self.ring.set_visible(target.is_some());
        self.scrim.set_visible(target.is_none());

        if let Some(target) = target {
            scroll_into_view(&target);
        }
        self.overlay.queue_allocate();
        self.next.grab_focus();
    }

    /// Where an overlay child goes. The outline hugs the target and the card sits next to it.
    fn child_position(&self, child: &gtk::Widget) -> Option<gdk::Rectangle> {
        let is_ring = child == self.ring.upcast_ref::<gtk::Widget>();
        let is_card = child == self.card.upcast_ref::<gtk::Widget>();
        if !is_ring && !is_card {
            return None;
        }
        let target = self.state.borrow().target.clone();
        let area = target.and_then(|target| {
            let bounds = target.compute_bounds(&self.overlay)?;
            Some(Area {
                x: f64::from(bounds.x()) - RING_PAD,
                y: f64::from(bounds.y()) - RING_PAD,
                w: f64::from(bounds.width()) + 2.0 * RING_PAD,
                h: f64::from(bounds.height()) + 2.0 * RING_PAD,
            })
        });
        let round = |v: f64| v.round() as i32;
        if is_ring {
            let a = area.unwrap_or(Area {
                x: -100.0,
                y: -100.0,
                w: 0.0,
                h: 0.0,
            });
            return Some(gdk::Rectangle::new(
                round(a.x),
                round(a.y),
                round(a.w),
                round(a.h),
            ));
        }
        let (_, height, _, _) = self.card.measure(gtk::Orientation::Vertical, CARD_WIDTH);
        let bounds = (
            f64::from(self.overlay.width()),
            f64::from(self.overlay.height()),
        );
        let (x, y) = tour::place_card(area, (f64::from(CARD_WIDTH), f64::from(height)), bounds);
        Some(gdk::Rectangle::new(round(x), round(y), CARD_WIDTH, height))
    }

    fn finish(&self) {
        if self.finished.replace(true) {
            return;
        }
        if let Some(window) = self.window.upgrade() {
            window.remove_controller(&self.keys);
            window.set_content(None::<&gtk::Widget>);
            self.overlay.set_child(None::<&gtk::Widget>);
            window.set_content(Some(&self.content));
        }
        if let Some(source) = self.poll.take() {
            source.remove();
        }
        ACTIVE.with_borrow_mut(|active| *active = None);
    }
}

/// Scroll the page so that the widget is in view. Done after the next layout, because a page
/// that was just opened has not been laid out yet.
fn scroll_into_view(target: &gtk::Widget) {
    for delay in [0, 150] {
        glib::timeout_add_local_once(
            Duration::from_millis(delay),
            clone!(
                #[weak]
                target,
                move || {
                    let Some(scrolled) = target
                        .ancestor(gtk::ScrolledWindow::static_type())
                        .and_downcast::<gtk::ScrolledWindow>()
                    else {
                        return;
                    };
                    let Some(bounds) = target.compute_bounds(&scrolled) else {
                        return;
                    };
                    let adjustment = scrolled.vadjustment();
                    let page = adjustment.page_size();
                    let (top, bottom) = (
                        f64::from(bounds.y()),
                        f64::from(bounds.y() + bounds.height()),
                    );
                    // The card needs room too, so keep the target away from the very edge.
                    let margin = 24.0;
                    if bottom > page - margin {
                        adjustment.set_value(
                            adjustment.value() + (bottom - page + margin).min(top - margin),
                        );
                    } else if top < margin {
                        adjustment.set_value(adjustment.value() + top - margin);
                    }
                }
            ),
        );
    }
}
