//! Problems that last until the user does something about them. They are shown at the top of the
//! Connections page, because a toast would be gone before the user connects it with what does not
//! work.

use adw::prelude::*;
use adw::subclass::prelude::*;
use gtk::glib;

use mousehole_ipc::FrontendRequest;

use super::Window;

impl Window {
    /// Show why other computers cannot connect to this one, or that they can (`None`).
    pub(super) fn set_listen_problem(&self, problem: Option<String>) {
        let problem = problem.map(|reason| {
            format!("{reason} If you change the port, enter it on your other computers too.")
        });
        self.show_problem(&self.imp().listen_problem_row, problem);
    }

    /// Try the same port again.
    pub(super) fn retry_listening(&self) {
        self.request(FrontendRequest::ChangePort(self.imp().port.get()));
    }

    /// Show why the configuration file is not used or cannot be saved, or that all is well
    /// (`None`).
    pub(super) fn set_config_problem(&self, problem: Option<String>) {
        self.show_problem(&self.imp().config_problem_row, problem);
    }

    fn show_problem(&self, row: &adw::ActionRow, problem: Option<String>) {
        row.set_visible(problem.is_some());
        row.set_subtitle(&glib::markup_escape_text(&problem.unwrap_or_default()));
        let imp = self.imp();
        imp.problem_group.set_visible(
            imp.listen_problem_row.get_visible() || imp.config_problem_row.get_visible(),
        );
    }
}
