use std::cell::{Cell, RefCell};
use std::sync::OnceLock;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::subclass::{InitializingObject, Signal};
use gtk::glib::{Properties, clone};
use gtk::{
    Button, CompositeTemplate, EventControllerFocus, EventControllerScroll, Label, PositionType,
    PropagationPhase, Scale, SpinButton, glib,
};
use mousehole_ipc::{DEFAULT_POINTER_SPEED, POINTER_SPEED_RANGE};

use crate::pending_edit::PendingEdit;

/// Speeds at which the slider has a labelled mark and holds on for a moment while it is dragged.
const MARKS: [u16; 5] = [50, 100, 150, 200, 300];

#[derive(CompositeTemplate, Default, Properties)]
#[properties(wrapper_type = super::PointerSpeedRow)]
#[template(resource = "/dev/leonliu/Mousehole/pointer_speed_row.ui")]
pub struct PointerSpeedRow {
    #[template_child]
    pub title_label: TemplateChild<Label>,
    #[template_child]
    pub subtitle_label: TemplateChild<Label>,
    #[template_child]
    pub suggestion_button: TemplateChild<Button>,
    /// Covers only the usual speeds. With all possible ones, the marks would be too close together
    /// to aim at, so it stays at its end if a higher number is typed.
    #[template_child]
    pub scale: TemplateChild<Scale>,
    /// Takes every possible speed. The number in it is the one that counts.
    #[template_child]
    pub spin: TemplateChild<SpinButton>,
    #[property(get, set)]
    subtitle: RefCell<String>,
    suggestion: Cell<Option<u16>>,
    edit: PendingEdit,
    /// Set while the row itself changes the slider and the number, so that this is not taken for
    /// an edit by the user and sent to the daemon.
    showing: Cell<bool>,
}

#[glib::object_subclass]
impl ObjectSubclass for PointerSpeedRow {
    // `NAME` needs to match `class` attribute of template
    const NAME: &'static str = "PointerSpeedRow";
    type Type = super::PointerSpeedRow;
    type ParentType = adw::PreferencesRow;

    fn class_init(klass: &mut Self::Class) {
        klass.bind_template();
        klass.bind_template_callbacks();
    }

    fn instance_init(obj: &InitializingObject<Self>) {
        obj.init_template();
    }
}

#[glib::derived_properties]
impl ObjectImpl for PointerSpeedRow {
    fn constructed(&self) {
        self.parent_constructed();
        let obj = self.obj();
        for (property, label) in [
            ("title", &self.title_label),
            ("subtitle", &self.subtitle_label),
        ] {
            obj.bind_property(property, &label.get(), "label")
                .sync_create()
                .build();
        }
        self.setup_controls();
        self.show(DEFAULT_POINTER_SPEED);
        self.connect_controls();
    }

    fn signals() -> &'static [Signal] {
        static SIGNALS: OnceLock<Vec<Signal>> = OnceLock::new();
        SIGNALS.get_or_init(|| {
            vec![
                Signal::builder("speed-chosen")
                    .param_types([u32::static_type()])
                    .build(),
            ]
        })
    }
}

#[gtk::template_callbacks]
impl PointerSpeedRow {
    #[template_callback]
    fn handle_use_suggestion(&self, _: &Button) {
        if let Some(percent) = self.suggestion.get() {
            self.edit.take();
            self.choose(percent);
        }
    }

    fn setup_controls(&self) {
        let (slowest, fastest) = (POINTER_SPEED_RANGE.start(), POINTER_SPEED_RANGE.end());
        self.spin
            .set_range(f64::from(*slowest), f64::from(*fastest));
        for mark in MARKS {
            self.scale.add_mark(
                f64::from(mark),
                PositionType::Bottom,
                Some(&mark.to_string()),
            );
        }
        let label = [gtk::accessible::Property::Label("Pointer speed in percent")];
        self.scale.update_property(&label);
        self.spin.update_property(&label);
        ignore_scrolling(&*self.scale);
        ignore_scrolling(&*self.spin);
    }

    fn connect_controls(&self) {
        self.scale.connect_value_changed(clone!(
            #[weak(rename_to = row)]
            self,
            move |scale| {
                if !row.showing.get() {
                    row.show(scale.value().round() as u16);
                    row.edited();
                }
            }
        ));
        self.spin.connect_value_changed(clone!(
            #[weak(rename_to = row)]
            self,
            move |spin| {
                if !row.showing.get() {
                    row.show(spin.value().round() as u16);
                    row.edited();
                }
            }
        ));
        // Typing changes only the text. The value follows when the field is left.
        self.spin.connect_changed(clone!(
            #[weak(rename_to = row)]
            self,
            move |_| {
                if !row.showing.get() {
                    row.edited();
                }
            }
        ));
        let focus = EventControllerFocus::new();
        focus.connect_leave(clone!(
            #[weak(rename_to = row)]
            self,
            move |_| row.send()
        ));
        self.obj().add_controller(focus);
    }

    /// The user changed the number. It is sent after a pause, since a slider that is dragged
    /// passes many numbers.
    fn edited(&self) {
        self.edit.start(clone!(
            #[weak(rename_to = row)]
            self,
            move || row.send()
        ));
    }

    fn send(&self) {
        if !self.edit.take() {
            return;
        }
        // A number out of range may be the beginning of a longer one. If the user leaves it like
        // this, GTK corrects it when the field loses the focus, which counts as another edit.
        if let Some(percent) = self.typed_speed() {
            self.choose(percent);
        }
    }

    fn choose(&self, percent: u16) {
        self.show(percent);
        self.obj()
            .emit_by_name::<()>("speed-chosen", &[&u32::from(percent)]);
    }

    /// The number in the field, if it is a possible speed.
    fn typed_speed(&self) -> Option<u16> {
        let percent = self.spin.text().trim().parse().ok()?;
        POINTER_SPEED_RANGE.contains(&percent).then_some(percent)
    }

    pub(super) fn is_being_edited(&self) -> bool {
        let typed = self.typed_speed().map(f64::from);
        self.edit.is_pending() || typed != Some(self.spin.value())
    }

    pub(super) fn show(&self, percent: u16) {
        self.showing.set(true);
        self.spin.set_value(f64::from(percent));
        self.scale.set_value(f64::from(percent));
        self.showing.set(false);
        self.update_suggestion_button();
    }

    pub(super) fn set_suggestion(&self, percent: Option<u16>) {
        self.suggestion.set(percent);
        self.update_suggestion_button();
    }

    fn update_suggestion_button(&self) {
        let current = self.spin.value().round() as u16;
        let suggestion = self.suggestion.get().filter(|s| is_noticeable(*s, current));
        if let Some(percent) = suggestion {
            self.suggestion_button
                .set_label(&format!("Use suggested: {percent}%"));
        }
        self.suggestion_button.set_visible(suggestion.is_some());
    }
}

/// Whether the pointer feels different at these speeds. Below that, offering the one in place of
/// the other would only make the user wonder what is wrong.
fn is_noticeable(suggested: u16, current: u16) -> bool {
    u32::from(suggested.abs_diff(current)) * 100 >= u32::from(current) * 3
}

/// Let the page scroll when the pointer is over this widget. Sliders and number fields change
/// their value instead by default, which happens by accident in a page that scrolls.
fn ignore_scrolling(widget: &impl IsA<gtk::Widget>) {
    for controller in widget
        .observe_controllers()
        .iter::<glib::Object>()
        .flatten()
    {
        if let Ok(scroll) = controller.downcast::<EventControllerScroll>() {
            scroll.set_propagation_phase(PropagationPhase::None);
        }
    }
}

impl WidgetImpl for PointerSpeedRow {}
impl ListBoxRowImpl for PointerSpeedRow {}
impl PreferencesRowImpl for PointerSpeedRow {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_noticeably_different_speed_is_suggested() {
        assert!(is_noticeable(156, 100));
        assert!(is_noticeable(97, 100));
        assert!(!is_noticeable(102, 100));
        assert!(!is_noticeable(305, 300));
        assert!(is_noticeable(11, 10));
    }
}
