//! Helping the user let Mousehole through this computer's firewall: the setup dialog, and
//! the warning at the top of the Connections page. The commands come from
//! [`mousehole_ipc::firewall`], which `mousehole cli doctor` uses too.

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::{gdk, gio, glib};

use mousehole_ipc::firewall::{self, FirewallStatus, TargetOs};

use super::Window;

impl Window {
    /// Explain the firewall setup for this OS, and offer to copy or run the commands.
    pub(super) fn open_firewall_setup(&self) {
        let os = firewall::host_os();
        let port = self.imp().port.get();
        let exe = current_exe_string();
        let commands = render_commands(&firewall::suggestions(
            os.unwrap_or(TargetOs::Linux),
            &exe,
            port,
        ));

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_top(18)
            .margin_bottom(18)
            .margin_start(18)
            .margin_end(18)
            .build();
        let heading = paragraph("Let other computers reach this one");
        heading.add_css_class("title-3");
        body.append(&heading);
        let explanation = paragraph(&setup_explanation(os, port));
        explanation.add_css_class("dim-label");
        body.append(&explanation);
        if let Some(name) = own_local_name() {
            let name_hint = paragraph("");
            name_hint.set_markup(&format!(
                "On the other computer, enter this one as <b>{}</b>, or enter its IP address.",
                glib::markup_escape_text(&name)
            ));
            name_hint.set_selectable(true);
            body.append(&name_hint);
        }
        body.append(&commands_expander(&commands));
        let note = paragraph(match os {
            Some(_) => {
                "Review the commands before you run them. \u{201c}Apply as administrator\u{201d} runs \
                 the firewall commands for you and asks for an administrator password. You \
                 can also run \u{201c}mousehole cli doctor --apply\u{201d} in an administrator terminal."
            }
            None => {
                "Mousehole cannot run the commands for you on this system. Review them \
                 before you run them yourself."
            }
        });
        note.add_css_class("dim-label");
        note.add_css_class("caption");
        body.append(&note);

        let buttons = gtk::Box::builder()
            .spacing(6)
            .halign(gtk::Align::End)
            .margin_top(6)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        let copy = gtk::Button::with_label("Copy commands");
        copy.connect_clicked(clone!(
            #[weak(rename_to = window)]
            self,
            move |_| {
                if let Some(display) = gdk::Display::default() {
                    display.clipboard().set_text(&commands);
                    window.show_toast("Copied the setup commands to the clipboard");
                }
            }
        ));
        buttons.append(&copy);
        if let Some(argv) = self.apply_command() {
            let apply = gtk::Button::with_label("Apply as administrator");
            apply.connect_clicked(clone!(
                #[weak(rename_to = window)]
                self,
                move |button| window.run_firewall_setup(button, &argv)
            ));
            buttons.append(&apply);
        }
        let close = gtk::Button::with_label("Close");
        close.add_css_class("suggested-action");
        buttons.append(&close);

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&adw::HeaderBar::new());
        root.append(
            &gtk::ScrolledWindow::builder()
                .vexpand(true)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .child(&body)
                .build(),
        );
        root.append(&buttons);

        let dialog = adw::Window::builder()
            .title("Firewall setup")
            .modal(true)
            .transient_for(self)
            .default_width(600)
            .default_height(560)
            .content(&root)
            .build();
        close.connect_clicked(clone!(
            #[weak]
            dialog,
            move |_| dialog.close()
        ));
        dialog.present();
    }

    /// The command that sets up the firewall of this OS, including the request for
    /// administrator rights. `None` if Mousehole cannot do it on this OS.
    fn apply_command(&self) -> Option<Vec<String>> {
        let os = firewall::host_os()?;
        let port = self.imp().port.get();
        let commands = firewall::apply_commands(os, &current_exe_string(), port);
        firewall::elevated_apply_command(os, &commands)
    }

    /// Set up the firewall from the button in the warning.
    pub(super) fn apply_firewall_warning(&self) {
        if let Some(argv) = self.apply_command() {
            let button = self.imp().firewall_apply_button.get();
            self.run_firewall_setup(&button, &argv);
        }
    }

    /// Run the command from [`Self::apply_command`]. The OS itself asks for the password.
    /// `button` is disabled meanwhile.
    fn run_firewall_setup(&self, button: &gtk::Button, argv: &[String]) {
        let subprocess = match gio::Subprocess::newv(&os_args(argv), gio::SubprocessFlags::NONE) {
            Ok(subprocess) => subprocess,
            Err(e) => {
                self.show_toast(&format!("Could not start the firewall setup: {e}"));
                return;
            }
        };
        let label = button.label().unwrap_or_default();
        button.set_sensitive(false);
        button.set_label("Applying…");
        self.show_toast("Setting up the firewall. Approve the administrator prompt.");
        subprocess.wait_check_async(
            gio::Cancellable::NONE,
            clone!(
                #[weak(rename_to = window)]
                self,
                #[weak]
                button,
                move |result| {
                    button.set_sensitive(true);
                    button.set_label(&label);
                    match result {
                        Ok(()) => {
                            window.show_toast("The firewall now allows Mousehole");
                            // Hides the warning only if the new rule is really there.
                            window.detect_firewall_status();
                        }
                        Err(_) => window.show_toast(
                            "The firewall setup was cancelled or failed. You can copy the \
                             commands from the Settings page and run them yourself.",
                        ),
                    }
                }
            ),
        );
    }

    /// Check in the background whether the firewall lets other computers in, and show or
    /// hide the warning. Does nothing on systems where Mousehole has no such check.
    pub(crate) fn detect_firewall_status(&self) {
        let probes =
            firewall::host_os().and_then(|os| firewall::inbound_probes(os, &current_exe_string()));
        let Some(probes) = probes else {
            return;
        };
        glib::spawn_future_local(clone!(
            #[weak(rename_to = window)]
            self,
            async move {
                let status = run_inbound_probes(probes).await;
                log::debug!("inbound firewall status: {status}");
                window.show_firewall_status(status);
            }
        ));
    }

    /// An unknown status shows no warning, since it might be wrong.
    fn show_firewall_status(&self, status: FirewallStatus) {
        let warning = match status {
            FirewallStatus::Missing => Some((
                "The firewall does not allow Mousehole yet",
                "Other computers can't reach this one until you allow it",
            )),
            FirewallStatus::Blocked => Some((
                "The firewall is blocking Mousehole",
                "A firewall rule stops other computers from reaching this one. Allowing \
                 Mousehole removes that rule.",
            )),
            FirewallStatus::Allowed | FirewallStatus::Unknown => None,
        };
        let imp = self.imp();
        imp.firewall_group.set_visible(warning.is_some());
        if let Some((title, subtitle)) = warning {
            imp.firewall_status_row.set_title(title);
            imp.firewall_status_row.set_subtitle(subtitle);
        }
    }
}

fn paragraph(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .wrap(true)
        .build()
}

fn commands_expander(commands: &str) -> gtk::Expander {
    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .top_margin(6)
        .bottom_margin(6)
        .left_margin(6)
        .right_margin(6)
        .build();
    view.buffer().set_text(commands);
    let scroller = gtk::ScrolledWindow::builder()
        .min_content_height(200)
        .vexpand(true)
        .child(&view)
        .build();
    scroller.add_css_class("card");
    gtk::Expander::builder()
        .label("Show the exact commands")
        .child(&scroller)
        .build()
}

fn setup_explanation(os: Option<TargetOs>, port: u16) -> String {
    match os {
        Some(TargetOs::Windows) => format!(
            "Windows blocks incoming connections by default, so other computers can't \
             reach Mousehole until you allow it. The steps below first remove old rules \
             for Mousehole, including a \u{201c}block\u{201d} rule that Windows adds when a \
             firewall prompt is dismissed and that overrides every other rule. Then they \
             allow Mousehole on port {port} (TCP and UDP) for private and domain networks \
             only, not for public networks."
        ),
        Some(TargetOs::MacOs) => format!(
            "The macOS firewall may block incoming connections to Mousehole. The steps \
             below register and unblock it, and check that the \u{201c}.local\u{201d} name of \
             the other computer can be found. Mousehole uses port {port} (TCP and UDP)."
        ),
        Some(TargetOs::Linux) => format!(
            "If this computer has a firewall, other computers can't reach Mousehole until \
             port {port} (TCP and UDP) is allowed. The commands below open it with \
             firewalld or ufw."
        ),
        None => format!(
            "Make sure this computer's firewall allows incoming connections to port {port} \
             (TCP and UDP)."
        ),
    }
}

/// The commands as text to copy, each below a comment saying what it does.
fn render_commands(suggestions: &[firewall::Suggestion]) -> String {
    let blocks: Vec<String> = suggestions
        .iter()
        .map(|s| {
            let admin = if s.needs_admin { " [needs admin]" } else { "" };
            format!("# {}{admin}\n{}", s.description, s.shell())
        })
        .collect();
    blocks.join("\n\n")
}

/// The path of this program, which the firewall rules apply to.
fn current_exe_string() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "mousehole".to_string())
}

/// The name other computers can find this one by.
fn own_local_name() -> Option<String> {
    to_local_name(hostname::get().ok()?.to_str()?)
}

/// Add `.local` to a hostname without a domain. Macs only find such names over mDNS, which
/// needs the suffix.
fn to_local_name(host: &str) -> Option<String> {
    if host.is_empty() {
        None
    } else if host.contains('.') {
        Some(host.to_string())
    } else {
        Some(format!("{host}.local"))
    }
}

async fn run_inbound_probes(probes: firewall::InboundProbes) -> FirewallStatus {
    let (Some(allow), Some(block)) = (
        probe_stdout(&probes.allow_rule).await,
        probe_stdout(&probes.block_rule).await,
    ) else {
        return FirewallStatus::Unknown;
    };
    firewall::classify_inbound_status(
        firewall::parse_windows_allow_rule(&allow),
        firewall::parse_windows_block_rule(&block),
    )
}

/// The output of a command, or `None` if it could not run. Ignores the exit status, because
/// PowerShell also reports a failure if there is no matching rule, and that is an answer.
async fn probe_stdout(argv: &[String]) -> Option<String> {
    let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE;
    let subprocess = gio::Subprocess::newv(&os_args(argv), flags).ok()?;
    let (stdout, _stderr) = subprocess.communicate_utf8_future(None).await.ok()?;
    Some(stdout.map(|s| s.to_string()).unwrap_or_default())
}

fn os_args(argv: &[String]) -> Vec<&std::ffi::OsStr> {
    argv.iter().map(std::ffi::OsStr::new).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_suffix_is_added_to_bare_hostnames_only() {
        assert_eq!(to_local_name("my-pc").as_deref(), Some("my-pc.local"));
        assert_eq!(to_local_name("my-pc.local").as_deref(), Some("my-pc.local"));
        assert_eq!(
            to_local_name("host.example.com").as_deref(),
            Some("host.example.com")
        );
        assert_eq!(to_local_name(""), None);
    }

    #[test]
    fn rendered_commands_include_description_and_shell() {
        let suggestions = firewall::suggestions(TargetOs::Linux, "/usr/bin/mousehole", 4242);
        let text = render_commands(&suggestions);
        assert_eq!(
            text.lines().filter(|l| l.starts_with("# ")).count(),
            suggestions.len()
        );
        assert!(text.contains("4242/tcp"));
        assert!(text.contains("4242/udp"));
        assert!(!text.ends_with('\n'));
    }

    #[test]
    fn windows_explanation_mentions_private_scope_and_port() {
        let text = setup_explanation(Some(TargetOs::Windows), 4242);
        assert!(text.contains("4242"));
        assert!(text.to_lowercase().contains("private"));
    }
}
