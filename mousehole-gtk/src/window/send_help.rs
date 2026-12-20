//! The note behind the question mark next to "Received files". It says how to send files, and can
//! lead the user to the place where that is done.

use std::{cell::RefCell, rc::Rc, time::Duration};

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::glib;

use super::Window;

/// Long enough to move the pointer from the question mark into the note.
const CLOSE_DELAY: Duration = Duration::from_millis(1000);

const HOW_TO_SEND: &str = if cfg!(target_os = "macos") {
    "Drag files to the Mousehole icon in the menu bar to send them to all connected computers. To \
     choose one computer, open it under Connections and drop the files there."
} else if cfg!(windows) {
    "Drag files to the Mousehole icon next to the clock and hold them there, until a place to drop \
     them opens. If Windows hides the icon, hold them over the arrow (^). This sends them to all \
     connected computers. To choose one computer, open it under Connections and drop the files \
     there."
} else {
    "Open a computer under Connections and drop files there, send the files you copied, or choose \
     them."
};

impl Window {
    /// The note opens when the pointer is over the question mark or when it is pressed. It stays
    /// while the pointer is over either.
    pub(super) fn setup_send_help(&self) {
        let button = self.imp().send_help_button.get();
        let popover = gtk::Popover::new();
        // Otherwise it takes the pointer away from the button, which then seems to have left it.
        popover.set_autohide(false);
        popover.set_child(Some(&self.send_help_content(&popover)));
        popover.set_parent(&button);
        button.connect_destroy(clone!(
            #[weak]
            popover,
            move |_| popover.unparent()
        ));
        button.connect_clicked(clone!(
            #[weak]
            popover,
            move |_| popover.popup()
        ));

        let closing: Rc<RefCell<Option<glib::SourceId>>> = Rc::default();
        for widget in [button.upcast_ref::<gtk::Widget>(), popover.upcast_ref()] {
            let motion = gtk::EventControllerMotion::new();
            motion.connect_enter(clone!(
                #[weak]
                popover,
                #[strong]
                closing,
                move |_, _, _| {
                    if let Some(timer) = closing.take() {
                        timer.remove();
                    }
                    popover.popup();
                }
            ));
            motion.connect_leave(clone!(
                #[weak]
                popover,
                #[strong]
                closing,
                move |_| {
                    let timer = glib::timeout_add_local_once(
                        CLOSE_DELAY,
                        clone!(
                            #[weak]
                            popover,
                            #[strong]
                            closing,
                            move || {
                                closing.take();
                                popover.popdown();
                            }
                        ),
                    );
                    if let Some(previous) = closing.replace(Some(timer)) {
                        previous.remove();
                    }
                }
            ));
            widget.add_controller(motion);
        }
        // for the keyboard, which never leaves with a pointer
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(clone!(
            #[weak]
            popover,
            move |focus| {
                if !focus.contains_focus() {
                    popover.popdown();
                }
            }
        ));
        button.add_controller(focus);
    }

    fn send_help_content(&self, popover: &gtk::Popover) -> gtk::Box {
        let title = gtk::Label::builder()
            .label("How to send files")
            .xalign(0.0)
            .css_classes(["heading"])
            .build();
        let text = gtk::Label::builder()
            .label(HOW_TO_SEND)
            .xalign(0.0)
            .wrap(true)
            .max_width_chars(38)
            .build();
        let show = gtk::Button::builder()
            .label("Show me")
            .halign(gtk::Align::End)
            .css_classes(["suggested-action"])
            .build();
        show.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            #[weak]
            popover,
            move |_| {
                popover.popdown();
                window.show_how_to_send_files();
            }
        ));
        let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
        for margin in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
            content.set_property(margin, 6);
        }
        content.append(&title);
        content.append(&text);
        content.append(&show);
        content
    }

    fn show_how_to_send_files(&self) {
        let imp = self.imp();
        imp.sidebar_list
            .select_row(imp.sidebar_list.row_at_index(0).as_ref());
        match self.client_for_files().and_then(|h| self.row_by_handle(h)) {
            Some(row) => row.reveal_send_files(),
            None => {
                self.show_toast("Pair with another computer first. Files can be sent to it then.")
            }
        }
    }
}
