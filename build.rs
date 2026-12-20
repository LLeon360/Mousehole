use shadow_rs::ShadowBuilder;
use std::{path::Path, process::Command};

fn main() {
    ShadowBuilder::builder()
        .deny_const(Default::default())
        .build()
        .expect("shadow build");
    rerun_after_commit();
    #[cfg(windows)]
    embed_windows_resources();

    let unix = cfg!(unix);
    let macos = cfg!(target_os = "macos");

    let layer_shell_capture = cfg!(feature = "layer_shell_capture");
    let libei_capture = cfg!(feature = "libei_capture");
    let x11_capture = cfg!(feature = "x11_capture");

    let libei_emulation = cfg!(feature = "libei_emulation");
    let x11_emulation = cfg!(feature = "x11_emulation");
    let wlroots_emulation = cfg!(feature = "wlroots_emulation");
    let rdp_emulation = cfg!(feature = "rdp_emulation");

    let layer_shell_capture = unix && !macos && layer_shell_capture;
    let libei_capture = unix && !macos && libei_capture;
    let x11_capture = unix && !macos && x11_capture;

    let libei_emulation = unix && !macos && libei_emulation;
    let rdp_emulation = unix && !macos && rdp_emulation;
    let wlroots_emulation = unix && !macos && wlroots_emulation;
    let x11_emulation = unix && !macos && x11_emulation;

    println!("cargo::rustc-check-cfg=cfg(layer_shell_capture)");
    println!("cargo::rustc-check-cfg=cfg(libei_capture)");
    println!("cargo::rustc-check-cfg=cfg(x11_capture)");

    println!("cargo::rustc-check-cfg=cfg(libei_emulation)");
    println!("cargo::rustc-check-cfg=cfg(rdp_emulation)");
    println!("cargo::rustc-check-cfg=cfg(wlroots_emulation)");
    println!("cargo::rustc-check-cfg=cfg(x11_emulation)");

    if layer_shell_capture {
        println!("cargo::rustc-cfg=layer_shell_capture");
    }
    if libei_capture {
        println!("cargo::rustc-cfg=libei_capture");
    }
    if x11_capture {
        println!("cargo::rustc-cfg=x11_capture");
    }

    if libei_emulation {
        println!("cargo::rustc-cfg=libei_emulation");
    }
    if rdp_emulation {
        println!("cargo::rustc-cfg=rdp_emulation");
    }
    if wlroots_emulation {
        println!("cargo::rustc-cfg=wlroots_emulation");
    }
    if x11_emulation {
        println!("cargo::rustc-cfg=x11_emulation");
    }
}

/// Add the icon and name that Windows shows for the program, for example in the taskbar and in the
/// firewall prompt. GTK also takes the icon of the window from here.
#[cfg(windows)]
fn embed_windows_resources() {
    const ICON: &str = "mousehole-gtk/resources/mousehole.ico";
    println!("cargo::rerun-if-changed={ICON}");
    winresource::WindowsResource::new()
        .set_icon(ICON)
        .set("ProductName", "Mousehole")
        .set("FileDescription", "Mousehole")
        .compile()
        .expect("could not compile the Windows resources");
}

/// The version contains the commit, which two computers compare to warn about different versions.
/// Cargo alone would not update it if only another crate of the workspace has changed.
fn rerun_after_commit() {
    let git = Command::new("git")
        .args(["rev-parse", "--git-path", "logs/HEAD"])
        .output();
    // there is no git repository when building from a source archive
    let Ok(output) = git else { return };
    let head_log = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() && Path::new(&head_log).exists() {
        println!("cargo::rerun-if-changed={head_log}");
    }
}
