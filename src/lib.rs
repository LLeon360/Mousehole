//! The Mousehole daemon, which runs on every computer that shares its keyboard and mouse.
//!
//! [`service`] holds the event loop that connects the other parts:
//! - `capture` takes the local keyboard and mouse once the pointer crosses a screen edge, and
//!   sends their input through `connect`, the connections to the computers we control
//! - `listen` accepts the connections of computers that control this one, using the socket in
//!   `udp_listener`, and `emulation` replays the input they send
//! - [`client`] keeps the settings and the state of the computers we control
//! - `dns` and `discovery` find other computers, and `crypto` decides which ones to trust
//! - [`config`] reads and writes the configuration file
//! - `lock` locks the screen

mod capture;
pub mod capture_test;
pub mod client;
pub mod config;
mod connect;
mod crypto;
mod desk;
mod discovery;
mod dns;
mod emulation;
pub mod emulation_test;
mod key_translation;
mod listen;
mod lock;
mod motion_scale;
pub mod service;
#[cfg(all(test, target_os = "linux"))]
mod simulation;
mod synced;
#[cfg(test)]
mod testing;
mod udp_listener;
