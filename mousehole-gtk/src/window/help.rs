//! The "?" next to a setting whose effect its row cannot explain in a line.

use gtk::prelude::*;

/// A button that shows `text` about the setting `topic`. It opens on a click and from the
/// keyboard, unlike a tooltip.
pub(super) fn help_button(topic: &str, text: &str) -> gtk::MenuButton {
    let label = gtk::Label::builder()
        .label(text)
        .wrap(true)
        .max_width_chars(44)
        .xalign(0.0)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(6)
        .margin_end(6)
        .build();
    let button = gtk::MenuButton::builder()
        // as a child, because a button with a label also draws an arrow
        .child(&gtk::Label::new(Some("?")))
        .valign(gtk::Align::Center)
        .css_classes(["flat", "circular"])
        .popover(&gtk::Popover::builder().child(&label).build())
        .build();
    button.update_property(&[gtk::accessible::Property::Label(&format!("About {topic}"))]);
    button
}
