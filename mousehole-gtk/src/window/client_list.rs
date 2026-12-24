//! The computers that can be controlled from here: the list under "Connections" and the
//! arrangement grid.

use std::path::PathBuf;

use adw::prelude::*;
use adw::subclass::prelude::*;
use glib::clone;
use gtk::{
    NoSelection, gio,
    glib::{self, closure_local},
};

use mousehole_ipc::{ClientConfig, ClientHandle, ClientState, FrontendRequest, Slot};

use super::Window;
use crate::{
    client_object::{ClientObject, commit_to_string},
    client_row::ClientRow,
    layout::{Arrangement, LayoutClient, THIS_COMPUTER},
    layout_grid::LayoutGrid,
};

impl Window {
    pub(super) fn setup_clients(&self) {
        let model = gio::ListStore::new::<ClientObject>();
        self.imp().clients.replace(Some(model.clone()));
        self.setup_layout_grid();
        self.imp().client_list.bind_model(
            Some(&NoSelection::new(Some(model))),
            clone!(
                #[weak(rename_to = window)]
                self,
                #[upgrade_or_panic]
                move |obj| {
                    let client = obj
                        .downcast_ref()
                        .expect("Expected object of type `ClientObject`.");
                    window.create_client_row(client).upcast()
                }
            ),
        );
    }

    /// Create the row for a client and turn its signals into requests to the daemon. The
    /// daemon answers with the client's new state, which updates the row.
    fn create_client_row(&self, client: &ClientObject) -> ClientRow {
        let row = ClientRow::new(client);
        let handle = client.handle();
        let connect = |signal, action: fn(&Window, ClientHandle, &[glib::Value])| {
            row.connect_local(
                signal,
                false,
                clone!(
                    #[weak(rename_to = window)]
                    self,
                    #[upgrade_or]
                    None,
                    move |values| {
                        let (_row, args) = values.split_first().expect("signal emitter");
                        action(&window, handle, args);
                        None
                    }
                ),
            );
        };

        connect("request-hostname-change", |window, handle, args| {
            let hostname = Some(arg::<String>(args)).filter(|s| !s.is_empty());
            window.request(FrontendRequest::UpdateHostname(handle, hostname));
        });
        connect("request-port-change", |window, handle, args| {
            let port = arg::<u32>(args) as u16;
            window.request(FrontendRequest::UpdatePort(handle, port));
        });
        connect("request-pointer-speed", |window, handle, args| {
            let percent = arg::<u32>(args) as u16;
            window.request(FrontendRequest::SetPointerSpeed(Some(handle), percent));
        });
        connect("request-activate", |window, handle, args| {
            window.request(FrontendRequest::Activate(handle, arg(args)));
        });
        connect("request-delete", |window, handle, _| {
            window.request(FrontendRequest::Delete(handle));
        });
        connect("request-dns", |window, handle, _| {
            window.request(FrontendRequest::ResolveDns(handle));
        });
        connect("request-send-files", |window, handle, _| {
            window.open_send_files_dialog(handle);
        });
        connect("request-send-clipboard-files", |window, handle, _| {
            window.request(FrontendRequest::SendClipboardFilesTo(handle));
        });
        connect("request-send-files-paths", |window, handle, args| {
            let paths = arg::<Vec<String>>(args);
            window.send_files(handle, paths.into_iter().map(PathBuf::from).collect());
        });
        row
    }

    fn setup_layout_grid(&self) {
        let grid = LayoutGrid::new();
        grid.connect_closure(
            "place-client",
            false,
            closure_local!(
                #[weak(rename_to = window)]
                self,
                move |_: LayoutGrid, handle: ClientHandle, x: i32, y: i32| {
                    let slot = Slot::new(x as i8, y as i8);
                    let this = window.imp().desk_map.get().1;
                    window.request(if handle == THIS_COMPUTER {
                        FrontendRequest::PlaceThisComputer(slot)
                    } else {
                        FrontendRequest::UpdatePosition(handle, slot - this)
                    });
                }
            ),
        );
        self.imp().layout_group.add(&grid);
        self.imp().layout_grid.replace(Some(grid));
    }

    /// Rebuild the arrangement grid. Needed after every change to the name, the position
    /// or the number of clients.
    pub(super) fn refresh_layout(&self) {
        let Some(grid) = self.imp().layout_grid.borrow().clone() else {
            return;
        };
        let shortcuts = self.imp().client_shortcuts.borrow().clone();
        let (shared, this) = self.imp().desk_map.get();
        let clients: Vec<LayoutClient> = self
            .clients()
            .iter::<ClientObject>()
            .flatten()
            .map(|client| LayoutClient {
                handle: client.handle(),
                label: client
                    .display_name()
                    .unwrap_or_else(|| "Unnamed computer".to_string()),
                slot: this + client.position().parse::<Slot>().unwrap_or_default(),
                active: client.active(),
                connected: self.imp().connected.borrow().contains(&client.handle()),
                shortcut: {
                    let place = this + client.position().parse::<Slot>().unwrap_or_default();
                    let own = shortcuts.get(&client.handle()).copied().flatten();
                    self.layout_label(self.shortcut_to(place, own))
                },
            })
            .collect();
        grid.set_arrangement(Arrangement {
            clients,
            this,
            shared,
        });
        let home = self.imp().shortcut_settings.borrow().home;
        let own_shortcut = self.shortcut_to(this, home);
        grid.set_own_shortcut(self.layout_label(own_shortcut).as_deref());
        self.refresh_shortcuts();
    }

    pub(super) fn clients(&self) -> gio::ListStore {
        self.imp()
            .clients
            .borrow()
            .clone()
            .expect("Could not get clients")
    }

    fn client_idx(&self, handle: ClientHandle) -> Option<u32> {
        self.clients()
            .iter::<ClientObject>()
            .position(|c| c.is_ok_and(|c| c.handle() == handle))
            .map(|idx| idx as u32)
    }

    pub(super) fn client_by_handle(&self, handle: ClientHandle) -> Option<ClientObject> {
        let idx = self.client_idx(handle)?;
        self.clients().item(idx).and_downcast()
    }

    pub(super) fn row_by_handle(&self, handle: ClientHandle) -> Option<ClientRow> {
        let idx = self.client_idx(handle)?;
        self.imp()
            .client_list
            .row_at_index(idx as i32)
            .and_downcast()
    }

    pub(super) fn request_client_create(&self) {
        self.request(FrontendRequest::Create);
    }

    pub(super) fn update_client_list(
        &self,
        clients: Vec<(ClientHandle, ClientConfig, ClientState)>,
    ) {
        for (handle, client, state) in clients {
            if self.client_idx(handle).is_some() {
                self.update_client_config(handle, client);
                self.update_client_state(handle, state);
            } else {
                self.new_client(handle, client, state);
            }
        }
    }

    pub(super) fn new_client(
        &self,
        handle: ClientHandle,
        client: ClientConfig,
        state: ClientState,
    ) {
        self.note_chosen_speed(handle, &client);
        self.note_shortcut(handle, &client);
        let offered_state = state.clone();
        let (connected, controllable) = (state.data_connected, state.alive);
        let (speed, suggested_speed) = (client.pointer_speed, state.suggested_pointer_speed);
        self.clients()
            .append(&ClientObject::new(handle, client, state));
        if let Some(row) = self.row_by_handle(handle) {
            row.set_connection_state(connected);
            row.set_game_mode(offered_state.game_mode);
            row.set_controllable_state(controllable);
            row.set_pointer_speed(speed);
            row.set_suggested_pointer_speed(suggested_speed);
        }
        self.note_suggested_speed(handle, &offered_state);
        self.track_connected(handle, connected);
        self.update_client_placeholder();
        self.refresh_layout();
    }

    pub(super) fn delete_client(&self, handle: ClientHandle) {
        let Some(idx) = self.client_idx(handle) else {
            log::warn!("could not find client with handle {handle}");
            return;
        };
        self.clients().remove(idx);
        self.forget_speed(handle);
        self.imp().client_shortcuts.borrow_mut().remove(&handle);
        self.track_connected(handle, false);
        self.update_client_placeholder();
        self.refresh_layout();
    }

    fn note_shortcut(&self, handle: ClientHandle, client: &ClientConfig) {
        self.imp()
            .client_shortcuts
            .borrow_mut()
            .insert(handle, client.shortcut);
    }

    pub(super) fn update_client_config(&self, handle: ClientHandle, client: ClientConfig) {
        let Some(row) = self.row_by_handle(handle) else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        self.note_chosen_speed(handle, &client);
        self.note_shortcut(handle, &client);
        row.set_hostname(client.hostname);
        row.set_port(client.port);
        row.set_position(client.slot);
        row.set_pointer_speed(client.pointer_speed);
        self.refresh_layout();
    }

    pub(super) fn update_client_state(&self, handle: ClientHandle, state: ClientState) {
        let (Some(row), Some(client)) = (self.row_by_handle(handle), self.client_by_handle(handle))
        else {
            log::warn!("could not find row for handle {handle}");
            return;
        };
        self.note_suggested_speed(handle, &state);
        row.set_active(state.active);
        row.set_connection_state(state.data_connected);
        row.set_game_mode(state.game_mode);
        row.set_controllable_state(state.alive);
        row.set_suggested_pointer_speed(state.suggested_pointer_speed);
        self.track_connected(handle, state.data_connected);
        self.refresh_layout();

        client.set_resolving(state.resolving);
        client.set_ips(
            state
                .ips
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
        );
        client.set_property("peer-commit", commit_to_string(state.peer_commit));
        row.refresh_version_status();
    }

    /// A client to explain sending files with, if possible one that is connected.
    pub(super) fn client_for_files(&self) -> Option<ClientHandle> {
        let connected = self.imp().connected.borrow().iter().min().copied();
        connected.or_else(|| {
            let first = self.clients().item(0).and_downcast::<ClientObject>();
            first.map(|client| client.handle())
        })
    }

    /// Remember which clients are connected, for files dropped at the menu bar or tray icon.
    fn track_connected(&self, handle: ClientHandle, connected: bool) {
        let mut set = self.imp().connected.borrow_mut();
        if connected {
            set.insert(handle);
        } else {
            set.remove(&handle);
        }
    }

    /// Set the placeholder only while the list is empty. GTK otherwise draws a line below
    /// the last row: https://gitlab.gnome.org/GNOME/gtk/-/merge_requests/6308
    fn update_client_placeholder(&self) {
        let placeholder = self.imp().client_placeholder.get();
        let empty = self.clients().n_items() == 0;
        self.imp()
            .client_list
            .set_placeholder(empty.then_some(&placeholder));
    }
}

/// The argument of a [`ClientRow`] signal.
fn arg<T: for<'a> glib::value::FromValue<'a>>(args: &[glib::Value]) -> T {
    args[0]
        .get()
        .expect("the type declared in `ClientRow::signals`")
}
