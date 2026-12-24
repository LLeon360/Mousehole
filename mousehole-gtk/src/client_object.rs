mod imp;

use gtk::glib::{self, Object};

use mousehole_ipc::{ClientConfig, ClientHandle, ClientState};

glib::wrapper! {
    pub struct ClientObject(ObjectSubclass<imp::ClientObject>);
}

impl ClientObject {
    pub fn new(handle: ClientHandle, client: ClientConfig, state: ClientState) -> Self {
        Object::builder()
            .property("handle", handle)
            .property("hostname", client.hostname)
            .property("port", client.port as u32)
            .property("position", client.slot.to_string())
            .property("active", state.active)
            .property(
                "ips",
                state
                    .ips
                    .iter()
                    .map(|ip| ip.to_string())
                    .collect::<Vec<_>>(),
            )
            .property("resolving", state.resolving)
            .property("peer-commit", commit_to_string(state.peer_commit))
            .build()
    }

    /// The hostname, or `None` if the user has not entered one yet.
    pub fn display_name(&self) -> Option<String> {
        self.hostname().filter(|name| !name.is_empty())
    }
}

/// The commit a Mousehole was built from, which computers send each other as ASCII. `None` if it
/// is not known. A build outside of a git repository sends only question marks.
pub fn commit_to_string(commit: Option<[u8; 8]>) -> Option<String> {
    let commit = String::from_utf8(commit?.to_vec()).ok()?;
    (!commit.starts_with('?')).then_some(commit)
}

#[derive(Default)]
pub struct ClientData {
    pub handle: ClientHandle,
    pub hostname: Option<String>,
    pub port: u32,
    pub active: bool,
    pub position: String,
    pub resolving: bool,
    pub ips: Vec<String>,
    pub peer_commit: Option<String>,
}
