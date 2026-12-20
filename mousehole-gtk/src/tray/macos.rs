//! The menu bar icon on macOS. A left click opens a small area to drop files on, a right
//! click opens a menu.
//!
//! This calls AppKit through `objc_msgSend`, which is declared once for every signature that is
//! used here.

#![allow(clashing_extern_declarations)]

use std::{
    cell::{Cell, RefCell},
    ffi::{CStr, CString, c_char, c_double, c_uint, c_void},
    path::PathBuf,
    ptr,
    sync::OnceLock,
    time::Duration,
};

use adw::prelude::*;
use gtk::{gio, glib};

use super::{ControlTarget, GameMode};
use crate::window::Window;

type Id = *mut c_void;
type Class = *mut c_void;
type Sel = *mut c_void;
type Bool = i8;

/// `NSRect`. It has to be passed by value as one struct: splitting it into four numbers works on
/// ARM64, which passes both in the same registers, but not on x86_64.
#[repr(C)]
#[derive(Clone, Copy)]
struct NsRect {
    x: c_double,
    y: c_double,
    width: c_double,
    height: c_double,
}

/// The views in the popover that change with what it says.
#[derive(Clone, Copy)]
struct PopoverContent {
    /// An upload symbol. It is hidden while files cannot be dropped.
    icon: Id,
    title: Id,
    /// A second, quieter line. It is hidden when there is nothing to add.
    detail: Id,
}

struct StatusItem {
    app: glib::WeakRef<adw::Application>,
    window: glib::WeakRef<Window>,
    _hold: gio::ApplicationHoldGuard,
    _delegate: Id,
    _status_item: Id,
    menu: Id,
    button: Id,
    popover: Id,
    content: PopoverContent,
    game_mode_item: Id,
    /// The image for game mode and the one for the rest of the time. `None` if the bundle
    /// lacks one, and then the image stays the same.
    icons: Option<(Id, Id)>,
    game_mode: Option<GameMode>,
    /// The popover was opened by [`set_remote`], not by a click.
    hint_open: bool,
    /// Another computer is controlled, so the text says how to return.
    remote_active: bool,
    /// The popover was opened by a file dragged to the icon, not by a click.
    spring_open: bool,
}

thread_local! {
    static STATUS_ITEM: RefCell<Option<StatusItem>> = const { RefCell::new(None) };
    /// Counts drag events. A close that was scheduled when a drag left only happens if no
    /// other drag event came during the delay.
    static DRAG_TOKEN: Cell<u64> = const { Cell::new(0) };
}

/// How long a file can be away from the icon and the popover before the popover closes again.
const SPRING_CLOSE_DELAY: Duration = Duration::from_millis(700);

pub fn setup(app: &adw::Application, window: &Window) {
    STATUS_ITEM.with(|item| {
        let already_initialized = item.borrow().is_some();
        if already_initialized {
            let mut cell = item.borrow_mut();
            if let Some(existing) = cell.as_mut() {
                existing.app.set(Some(app));
                existing.window.set(Some(window));
            }
            return;
        }

        unsafe {
            let hold = app.hold();

            let ns_app = msg_send_id(class(c"NSApplication"), sel(c"sharedApplication"));
            assert!(
                !ns_app.is_null(),
                "NSApplication sharedApplication returned null"
            );
            msg_send_bool_usize(ns_app, sel(c"setActivationPolicy:"), 1);

            let delegate = new_delegate();
            let game_mode_item = menu_item(c"Game mode", c"toggleGameMode:");
            let menu = menu(&[
                menu_item(c"Open Mousehole", c"showMousehole:"),
                game_mode_item,
                separator_item(),
                menu_item(c"Quit Mousehole", c"quitMousehole:"),
            ]);

            let status_bar = msg_send_id(class(c"NSStatusBar"), sel(c"systemStatusBar"));
            assert!(
                !status_bar.is_null(),
                "NSStatusBar systemStatusBar returned null"
            );
            let status_item = msg_send_id_f64(status_bar, sel(c"statusItemWithLength:"), -1.0);
            assert!(!status_item.is_null(), "statusItemWithLength returned null");
            // Without `retain`, the next autorelease pool drain frees it.
            let status_item = msg_send_id(status_item, sel(c"retain"));

            let button = msg_send_id(status_item, sel(c"button"));
            assert!(!button.is_null(), "NSStatusItem.button was null");
            let icons = set_button_image(button);
            make_button_a_drop_target(button);
            set_tooltip(button, "Mousehole");

            for item in menu_items(menu) {
                msg_send_void_id(item, sel(c"setTarget:"), delegate);
            }

            // Not `setMenu:`, which would open the menu on every click.
            msg_send_void_id(button, sel(c"setTarget:"), delegate);
            msg_send_void_sel(button, sel(c"setAction:"), sel(c"statusItemClicked:"));
            const EVENT_MASK_LEFT_MOUSE_DOWN: usize = 1 << 1;
            const EVENT_MASK_RIGHT_MOUSE_DOWN: usize = 1 << 3;
            msg_send_void_usize(
                button,
                sel(c"sendActionOn:"),
                EVENT_MASK_LEFT_MOUSE_DOWN | EVENT_MASK_RIGHT_MOUSE_DOWN,
            );

            let (popover, content) = build_drop_popover();

            install_reopen_handler(delegate);

            item.replace(Some(StatusItem {
                app: app.downgrade(),
                window: window.downgrade(),
                _hold: hold,
                _delegate: delegate,
                _status_item: status_item,
                menu,
                button,
                popover,
                content,
                game_mode_item,
                icons,
                game_mode: None,
                hint_open: false,
                remote_active: false,
                spring_open: false,
            }));
        }
    });
}

/// Show the template image, which macOS tints to match the menu bar. The app icon and the text
/// are there in case the bundle lacks it. Returns the images for [`StatusItem::icons`].
unsafe fn set_button_image(button: Id) -> Option<(Id, Id)> {
    if let Some(image) = load_menubar_template() {
        msg_send_void_bool(image, sel(c"setTemplate:"), 1);
        msg_send_void_id(button, sel(c"setImage:"), image);
        return load_game_mode_template().map(|game_mode| (game_mode, image));
    }
    if let Some(image) = load_app_icon() {
        msg_send_void_id(button, sel(c"setImage:"), image);
        return None;
    }
    log::warn!("no menu bar image available; falling back to text title");
    msg_send_void_id(button, sel(c"setTitle:"), nsstring(c"MH"));
    None
}

unsafe fn load_menubar_template() -> Option<Id> {
    load_resource_image(c"menubar-template", c"png", MENUBAR_ICON_SIZE)
}

/// The same image with a game controller to the right.
unsafe fn load_game_mode_template() -> Option<Id> {
    let image = load_resource_image(c"menubar-game-mode", c"png", 2.0 * MENUBAR_ICON_SIZE)?;
    msg_send_void_bool(image, sel(c"setTemplate:"), 1);
    Some(image)
}

unsafe fn load_app_icon() -> Option<Id> {
    // The bundle names its icon after the app (CFBundleIconFile), not "icon".
    load_resource_image(c"Mousehole", c"icns", MENUBAR_ICON_SIZE)
        .or_else(|| load_resource_image(c"icon", c"icns", MENUBAR_ICON_SIZE))
}

unsafe fn load_resource_image(name: &CStr, ext: &CStr, width: c_double) -> Option<Id> {
    let bundle = msg_send_id(class(c"NSBundle"), sel(c"mainBundle"));
    if bundle.is_null() {
        return None;
    }
    let mut path = msg_send_id_id_id(
        bundle,
        sel(c"pathForResource:ofType:"),
        nsstring(name),
        nsstring(ext),
    );
    if path.is_null() {
        // `cargo bundle` keeps the `target/` prefix of the `resources` entries in Cargo.toml,
        // so the menu bar PNG ends up in Resources/target/.
        path = msg_send_id_id_id_id(
            bundle,
            sel(c"pathForResource:ofType:inDirectory:"),
            nsstring(name),
            nsstring(ext),
            nsstring(c"target"),
        );
    }
    if path.is_null() {
        return None;
    }
    let image = msg_send_id_id(
        msg_send_id(class(c"NSImage"), sel(c"alloc")),
        sel(c"initWithContentsOfFile:"),
        path,
    );
    if image.is_null() {
        return None;
    }
    msg_send_void_size(image, sel(c"setSize:"), width, MENUBAR_ICON_SIZE);
    Some(image)
}

/// In points. This is the full height of the menu bar.
const MENUBAR_ICON_SIZE: c_double = 22.0;

unsafe fn menu(items: &[Id]) -> Id {
    let menu = msg_send_id(msg_send_id(class(c"NSMenu"), sel(c"alloc")), sel(c"init"));
    for item in items {
        msg_send_void_id(menu, sel(c"addItem:"), *item);
    }
    menu
}

unsafe fn menu_item(title: &CStr, action: &CStr) -> Id {
    msg_send_id_id_sel_id(
        msg_send_id(class(c"NSMenuItem"), sel(c"alloc")),
        sel(c"initWithTitle:action:keyEquivalent:"),
        nsstring(title),
        sel(action),
        nsstring(c""),
    )
}

unsafe fn separator_item() -> Id {
    msg_send_id(class(c"NSMenuItem"), sel(c"separatorItem"))
}

unsafe fn menu_items(menu: Id) -> Vec<Id> {
    let count = msg_send_usize(menu, sel(c"numberOfItems"));
    (0..count)
        .map(|idx| msg_send_id_usize(menu, sel(c"itemAtIndex:"), idx))
        .collect()
}

unsafe fn new_delegate() -> Id {
    let class = delegate_class();
    msg_send_id(msg_send_id(class, sel(c"alloc")), sel(c"init"))
}

fn delegate_class() -> Class {
    static CLASS: OnceLock<usize> = OnceLock::new();

    *CLASS.get_or_init(|| unsafe {
        let superclass = class(c"NSObject");
        let class_name = CString::new("MouseholeStatusItemDelegate").unwrap();
        let class = objc_allocateClassPair(superclass, class_name.as_ptr(), 0);
        assert!(!class.is_null(), "failed to allocate status item delegate");

        class_addMethod(
            class,
            sel(c"showMousehole:"),
            show_mousehole as *const c_void,
            c"v@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"toggleGameMode:"),
            toggle_game_mode as *const c_void,
            c"v@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"quitMousehole:"),
            quit_mousehole as *const c_void,
            c"v@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"statusItemClicked:"),
            status_item_clicked as *const c_void,
            c"v@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"handleReopenEvent:withReplyEvent:"),
            handle_reopen_event as *const c_void,
            c"v@:@@".as_ptr(),
        );
        objc_registerClassPair(class);
        class as usize
    }) as Class
}

extern "C" fn show_mousehole(_this: Id, _cmd: Sel, _sender: Id) {
    present_window();
}

extern "C" fn toggle_game_mode(_this: Id, _cmd: Sel, _sender: Id) {
    let window = STATUS_ITEM.with(|item| item.borrow().as_ref().and_then(|i| i.window.upgrade()));
    if let Some(window) = window {
        window.toggle_game_mode();
    }
}

extern "C" fn handle_reopen_event(_this: Id, _cmd: Sel, _event: Id, _reply: Id) {
    log::debug!("app opened again, showing the window");
    present_window();
}

fn present_window() {
    STATUS_ITEM.with(|item| {
        let item = item.borrow();
        let Some(item) = item.as_ref() else {
            return;
        };
        if let Some(window) = item.window.upgrade() {
            window.present();
        }

        unsafe {
            let ns_app = msg_send_id(class(c"NSApplication"), sel(c"sharedApplication"));
            msg_send_void_bool(ns_app, sel(c"activateIgnoringOtherApps:"), 1);
        }
    });
}

// Constants from AppKit.
/// `NSDragOperationCopy`
const NS_DRAG_OPERATION_COPY: usize = 1;
/// `NSPopoverBehaviorApplicationDefined`: stays until the app closes it.
const NS_POPOVER_BEHAVIOR_APPLICATION_DEFINED: isize = 0;
/// `NSPopoverBehaviorTransient`: closes when the user clicks elsewhere.
const NS_POPOVER_BEHAVIOR_TRANSIENT: isize = 1;
/// `NSRectEdgeMinY`: below the button.
const NS_RECT_EDGE_MIN_Y: usize = 1;
/// `NSTextAlignmentCenter`
///
/// Center and right have each other's value on Intel Macs.
const NS_TEXT_ALIGNMENT_CENTER: isize = if cfg!(target_arch = "x86_64") { 2 } else { 1 };
/// `NSEventTypeRightMouseDown`
const NS_EVENT_TYPE_RIGHT_MOUSE_DOWN: usize = 3;
/// `NSEventModifierFlagControl`. Control-click counts as a right click.
const NS_EVENT_MODIFIER_FLAG_CONTROL: usize = 1 << 18;

const NS_ORIENTATION_VERTICAL: isize = 1;
const NS_LAYOUT_ATTRIBUTE_CENTER_X: isize = 9;
const NS_STACK_VIEW_GRAVITY_CENTER: isize = 2;
const NS_FONT_WEIGHT_REGULAR: c_double = 0.0;
const NS_FONT_WEIGHT_SEMIBOLD: c_double = 0.3;

const DROP_TITLE: &str = "Drop files to send them";
const DROP_DETAIL: &str = "They go to all connected computers";
const NO_COMPUTER_TITLE: &str = "No computer is connected";

const DROP_ZONE_WIDTH: c_double = 260.0;
const DROP_ZONE_HEIGHT: c_double = 140.0;

extern "C" fn status_item_clicked(_this: Id, _cmd: Sel, _sender: Id) {
    // Release the borrow before calling AppKit. The menu runs the chosen action before it
    // returns, and that action borrows `STATUS_ITEM` too.
    let Some((menu, button, popover)) = STATUS_ITEM.with(|item| {
        item.borrow()
            .as_ref()
            .map(|i| (i.menu, i.button, i.popover))
    }) else {
        return;
    };
    unsafe {
        let ns_app = msg_send_id(class(c"NSApplication"), sel(c"sharedApplication"));
        let event = msg_send_id(ns_app, sel(c"currentEvent"));
        let secondary = if event.is_null() {
            false
        } else {
            let ty = msg_send_usize(event, sel(c"type"));
            let mods = msg_send_usize(event, sel(c"modifierFlags"));
            ty == NS_EVENT_TYPE_RIGHT_MOUSE_DOWN || (mods & NS_EVENT_MODIFIER_FLAG_CONTROL) != 0
        };

        if secondary {
            msg_send_void_id_point_id(
                menu,
                sel(c"popUpMenuPositioningItem:atLocation:inView:"),
                ptr::null_mut(),
                0.0,
                0.0,
                button,
            );
        } else {
            show_drop_prompt();
            toggle_popover(ns_app, popover, button);
        }
    }
}

/// Say that this keyboard and mouse now control the computer `remote.0`, and which shortcut
/// returns to this one, or that they control this one again. While another computer is
/// controlled, the tooltip and the popover say how to get back. The popover also opens by
/// itself, unless the user turned that off, because the pointer is on the other computer and
/// cannot click the icon.
pub fn set_remote(remote: ControlTarget) {
    // Release the borrow before calling AppKit.
    let Some((button, popover, content, hint_open)) = STATUS_ITEM.with(|item| {
        item.borrow_mut().as_mut().map(|i| {
            i.remote_active = remote.is_some();
            (i.button, i.popover, i.content, i.hint_open)
        })
    }) else {
        return;
    };
    let open_by_itself = remote.is_some() && crate::prefs::return_hint_enabled();
    unsafe {
        match remote {
            Some((name, bind)) => {
                let shortcut = crate::shortcut_button::shortcut_label(&bind);
                set_content(
                    content,
                    false,
                    &format!("Controlling {name}"),
                    &format!("Press {shortcut} to return"),
                );
                set_tooltip(
                    button,
                    &format!("Controlling {name}. Press {shortcut} to return."),
                );
                if open_by_itself {
                    // A click elsewhere must not close it: nobody clicks while the pointer is
                    // on the other computer, and the note is for them.
                    msg_send_void_isize(
                        popover,
                        sel(c"setBehavior:"),
                        NS_POPOVER_BEHAVIOR_APPLICATION_DEFINED,
                    );
                    // No `activateIgnoringOtherApps:`: that would pull this app to the front.
                    if msg_send_bool(popover, sel(c"isShown")) == 0 {
                        show_popover(popover, button);
                    }
                }
            }
            None => {
                show_drop_prompt();
                show_usual_tooltip();
                msg_send_void_isize(popover, sel(c"setBehavior:"), NS_POPOVER_BEHAVIOR_TRANSIENT);
                if hint_open && msg_send_bool(popover, sel(c"isShown")) != 0 {
                    msg_send_void_id(popover, sel(c"performClose:"), ptr::null_mut());
                }
            }
        }
    }
    STATUS_ITEM.with(|item| {
        if let Some(i) = item.borrow_mut().as_mut() {
            i.hint_open = open_by_itself;
        }
    });
}

/// Show in the image, the menu and the tooltip whether game mode is on.
pub fn set_game_mode(game_mode: Option<GameMode>) {
    // Release the borrow before calling AppKit.
    let Some((button, item, icons)) = STATUS_ITEM.with(|item| {
        item.borrow_mut().as_mut().map(|i| {
            i.game_mode = game_mode.clone();
            (i.button, i.game_mode_item, i.icons)
        })
    }) else {
        return;
    };
    unsafe {
        // `NSControlStateValueOn` is 1.
        msg_send_void_isize(item, sel(c"setState:"), isize::from(game_mode.is_some()));
        if let Some((with_controller, usual)) = icons {
            let image = if game_mode.is_some() {
                with_controller
            } else {
                usual
            };
            msg_send_void_id(button, sel(c"setImage:"), image);
        }
    }
    show_usual_tooltip();
}

/// The tooltip while no other computer is controlled. [`set_remote`] sets it for the other case.
fn show_usual_tooltip() {
    let Some((button, game_mode)) = STATUS_ITEM.with(|item| {
        item.borrow()
            .as_ref()
            .filter(|i| !i.remote_active)
            .map(|i| (i.button, i.game_mode.clone()))
    }) else {
        return;
    };
    let text = game_mode.map_or_else(|| "Mousehole".to_string(), |game_mode| game_mode.text());
    unsafe { set_tooltip(button, &text) };
}

/// Say that files can be dropped here, or that there is no computer to send them to. While
/// another computer is controlled, the text says how to return, and stays.
fn show_drop_prompt() {
    let Some((content, window)) = STATUS_ITEM.with(|item| {
        item.borrow()
            .as_ref()
            .filter(|i| !i.remote_active)
            .map(|i| (i.content, i.window.upgrade()))
    }) else {
        return;
    };
    let connected = window.is_some_and(|w| w.has_connected_computer());
    let (title, detail) = if connected {
        (DROP_TITLE, DROP_DETAIL)
    } else {
        (NO_COMPUTER_TITLE, "")
    };
    unsafe { set_content(content, connected, title, detail) };
}

unsafe fn set_content(content: PopoverContent, show_icon: bool, title: &str, detail: &str) {
    msg_send_void_bool(content.icon, sel(c"setHidden:"), Bool::from(!show_icon));
    set_text(content.title, title);
    set_text(content.detail, detail);
    msg_send_void_bool(
        content.detail,
        sel(c"setHidden:"),
        Bool::from(detail.is_empty()),
    );
}

unsafe fn set_text(label: Id, text: &str) {
    if let Ok(text) = CString::new(text) {
        msg_send_void_id(label, sel(c"setStringValue:"), nsstring(&text));
    }
}

unsafe fn set_tooltip(button: Id, text: &str) {
    if let Ok(text) = CString::new(text) {
        msg_send_void_id(button, sel(c"setToolTip:"), nsstring(&text));
    }
}

unsafe fn show_popover(popover: Id, button: Id) {
    // An empty rect stands for the whole button.
    msg_send_show_popover(
        popover,
        sel(c"showRelativeToRect:ofView:preferredEdge:"),
        NsRect {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        },
        button,
        NS_RECT_EDGE_MIN_Y,
    );
}

unsafe fn toggle_popover(ns_app: Id, popover: Id, button: Id) {
    if msg_send_bool(popover, sel(c"isShown")) != 0 {
        msg_send_void_id(popover, sel(c"performClose:"), ptr::null_mut());
        return;
    }
    // An app without a Dock icon is not active by default, and its popover would not get the
    // drag.
    msg_send_void_bool(ns_app, sel(c"activateIgnoringOtherApps:"), 1);
    show_popover(popover, button);
}

/// The popover with the area to drop files on, and what it shows.
unsafe fn build_drop_popover() -> (Id, PopoverContent) {
    let (drop_view, content) = new_drop_view();

    let controller = msg_send_id(
        msg_send_id(class(c"NSViewController"), sel(c"alloc")),
        sel(c"init"),
    );
    msg_send_void_id(controller, sel(c"setView:"), drop_view);

    let popover = msg_send_id(
        msg_send_id(class(c"NSPopover"), sel(c"alloc")),
        sel(c"init"),
    );
    msg_send_void_id(popover, sel(c"setContentViewController:"), controller);
    msg_send_void_isize(popover, sel(c"setBehavior:"), NS_POPOVER_BEHAVIOR_TRANSIENT);
    msg_send_void_size(
        popover,
        sel(c"setContentSize:"),
        DROP_ZONE_WIDTH,
        DROP_ZONE_HEIGHT,
    );
    (msg_send_id(popover, sel(c"retain")), content)
}

unsafe fn new_drop_view() -> (Id, PopoverContent) {
    let view_class = drop_view_class();
    let view = msg_send_id_rect(
        msg_send_id(view_class, sel(c"alloc")),
        sel(c"initWithFrame:"),
        NsRect {
            x: 0.0,
            y: 0.0,
            width: DROP_ZONE_WIDTH,
            height: DROP_ZONE_HEIGHT,
        },
    );

    // The value of `NSPasteboardTypeFileURL`.
    let types = msg_send_id_id(
        class(c"NSArray"),
        sel(c"arrayWithObject:"),
        nsstring(c"public.file-url"),
    );
    msg_send_void_id(view, sel(c"registerForDraggedTypes:"), types);

    // The stack centers the picture and the text as one block, and closes the gap when the
    // picture is hidden.
    let stack = msg_send_id(
        msg_send_id(class(c"NSStackView"), sel(c"alloc")),
        sel(c"init"),
    );
    msg_send_void_isize(stack, sel(c"setOrientation:"), NS_ORIENTATION_VERTICAL);
    msg_send_void_isize(stack, sel(c"setAlignment:"), NS_LAYOUT_ATTRIBUTE_CENTER_X);
    msg_send_void_f64(stack, sel(c"setSpacing:"), 4.0);
    msg_send_void_bool(
        stack,
        sel(c"setTranslatesAutoresizingMaskIntoConstraints:"),
        1,
    );
    msg_send_void_rect(
        stack,
        sel(c"setFrame:"),
        NsRect {
            x: 0.0,
            y: 0.0,
            width: DROP_ZONE_WIDTH,
            height: DROP_ZONE_HEIGHT,
        },
    );

    let icon = make_drop_icon();
    let title = make_label(13.0, NS_FONT_WEIGHT_SEMIBOLD, c"labelColor");
    let detail = make_label(12.0, NS_FONT_WEIGHT_REGULAR, c"secondaryLabelColor");
    for part in [icon, title, detail] {
        msg_send_void_id_isize(
            stack,
            sel(c"addView:inGravity:"),
            part,
            NS_STACK_VIEW_GRAVITY_CENTER,
        );
    }
    msg_send_void_f64_id(stack, sel(c"setCustomSpacing:afterView:"), 10.0, icon);
    msg_send_void_id(view, sel(c"addSubview:"), stack);

    let content = PopoverContent {
        icon,
        title,
        detail,
    };
    set_content(content, true, DROP_TITLE, DROP_DETAIL);
    (view, content)
}

/// An upload symbol in the gray of secondary text. SF Symbols came with macOS 11; on older
/// versions the view stays empty.
unsafe fn make_drop_icon() -> Id {
    let view = msg_send_id(
        msg_send_id(class(c"NSImageView"), sel(c"alloc")),
        sel(c"init"),
    );
    let ns_image = class(c"NSImage");
    let symbol_named = sel(c"imageWithSystemSymbolName:accessibilityDescription:");
    if msg_send_bool_sel(ns_image, sel(c"respondsToSelector:"), symbol_named) == 0 {
        return view;
    }
    let image = msg_send_id_id_id(
        ns_image,
        symbol_named,
        nsstring(c"tray.and.arrow.up"),
        ptr::null_mut(),
    );
    let config = msg_send_id_f64_f64(
        class(c"NSImageSymbolConfiguration"),
        sel(c"configurationWithPointSize:weight:"),
        34.0,
        NS_FONT_WEIGHT_REGULAR,
    );
    msg_send_void_id(view, sel(c"setImage:"), image);
    msg_send_void_id(view, sel(c"setSymbolConfiguration:"), config);
    let gray = msg_send_id(class(c"NSColor"), sel(c"secondaryLabelColor"));
    msg_send_void_id(view, sel(c"setContentTintColor:"), gray);
    view
}

unsafe fn make_label(size: c_double, weight: c_double, color: &CStr) -> Id {
    let label = msg_send_id(
        msg_send_id(class(c"NSTextField"), sel(c"alloc")),
        sel(c"init"),
    );
    let font = msg_send_id_f64_f64(
        class(c"NSFont"),
        sel(c"systemFontOfSize:weight:"),
        size,
        weight,
    );
    msg_send_void_id(label, sel(c"setFont:"), font);
    let color = msg_send_id(class(c"NSColor"), sel(color));
    msg_send_void_id(label, sel(c"setTextColor:"), color);
    msg_send_void_bool(label, sel(c"setEditable:"), 0);
    msg_send_void_bool(label, sel(c"setSelectable:"), 0);
    msg_send_void_bool(label, sel(c"setBezeled:"), 0);
    msg_send_void_bool(label, sel(c"setDrawsBackground:"), 0);
    msg_send_void_isize(label, sel(c"setAlignment:"), NS_TEXT_ALIGNMENT_CENTER);
    msg_send_void_f64(
        label,
        sel(c"setPreferredMaxLayoutWidth:"),
        DROP_ZONE_WIDTH - 48.0,
    );
    label
}

fn drop_view_class() -> Class {
    static CLASS: OnceLock<usize> = OnceLock::new();

    *CLASS.get_or_init(|| unsafe {
        let superclass = class(c"NSView");
        let class_name = CString::new("MouseholeDropView").unwrap();
        let class = objc_allocateClassPair(superclass, class_name.as_ptr(), 0);
        assert!(!class.is_null(), "failed to allocate drop view class");

        add_dragging_methods(class);
        objc_registerClassPair(class);
        class as usize
    }) as Class
}

/// The methods of NSDraggingDestination. In the type strings, `Q` is the unsigned integer
/// NSDragOperation, `c` is BOOL and `v` is void.
unsafe fn add_dragging_methods(class: Class) {
    for (name, imp) in [
        (c"draggingEntered:", dragging_entered as *const c_void),
        (c"draggingUpdated:", dragging_entered as *const c_void),
    ] {
        class_addMethod(class, sel(name), imp, c"Q@:@".as_ptr());
    }
    for (name, imp) in [
        (c"draggingExited:", dragging_exited as *const c_void),
        (c"draggingEnded:", dragging_exited as *const c_void),
    ] {
        class_addMethod(class, sel(name), imp, c"v@:@".as_ptr());
    }
    for (name, imp) in [
        (
            c"prepareForDragOperation:",
            prepare_for_drag as *const c_void,
        ),
        (c"performDragOperation:", perform_drag as *const c_void),
    ] {
        class_addMethod(class, sel(name), imp, c"c@:@".as_ptr());
    }
}

/// Let the menu bar icon itself take a drag, so that the popover opens when a file reaches it.
/// The button gets a subclass of its own class with the drag methods. Its clicks still work as
/// before, which a view laid over the button would break.
unsafe fn make_button_a_drop_target(button: Id) {
    let name = CString::new("MouseholeStatusButton").unwrap();
    let mut button_class = objc_getClass(name.as_ptr());
    if button_class.is_null() {
        button_class = objc_allocateClassPair(object_getClass(button), name.as_ptr(), 0);
        assert!(
            !button_class.is_null(),
            "failed to allocate status button class"
        );
        add_dragging_methods(button_class);
        objc_registerClassPair(button_class);
    }
    object_setClass(button, button_class);
    let types = msg_send_id_id(
        class(c"NSArray"),
        sel(c"arrayWithObject:"),
        nsstring(c"public.file-url"),
    );
    msg_send_void_id(button, sel(c"registerForDraggedTypes:"), types);
}

/// A file is over the icon or the popover. Open the popover if it is not open, so that the
/// file can be dropped there or on the icon, and keep it open while the file is over either.
extern "C" fn dragging_entered(_this: Id, _cmd: Sel, _sender: Id) -> usize {
    // Cancels a close that is waiting.
    DRAG_TOKEN.with(|t| t.set(t.get() + 1));
    let Some((button, popover)) =
        STATUS_ITEM.with(|item| item.borrow().as_ref().map(|i| (i.button, i.popover)))
    else {
        return NS_DRAG_OPERATION_COPY;
    };
    unsafe {
        if msg_send_bool(popover, sel(c"isShown")) != 0 {
            return NS_DRAG_OPERATION_COPY;
        }
        show_drop_prompt();
        // The popover only gets the drag if the app is active, as when it is opened by a click.
        let ns_app = msg_send_id(class(c"NSApplication"), sel(c"sharedApplication"));
        msg_send_void_bool(ns_app, sel(c"activateIgnoringOtherApps:"), 1);
        show_popover(popover, button);
    }
    STATUS_ITEM.with(|item| {
        if let Some(i) = item.borrow_mut().as_mut() {
            i.spring_open = true;
        }
    });
    NS_DRAG_OPERATION_COPY
}

/// The file left the icon or the popover, or the drag ended. Close the popover that it opened,
/// unless it came back, or went to the other one, within the delay.
extern "C" fn dragging_exited(_this: Id, _cmd: Sel, _sender: Id) {
    let token = DRAG_TOKEN.with(|t| {
        t.set(t.get() + 1);
        t.get()
    });
    glib::timeout_add_local_once(SPRING_CLOSE_DELAY, move || {
        if DRAG_TOKEN.with(Cell::get) != token {
            return;
        }
        close_spring_popover();
    });
}

fn close_spring_popover() {
    let Some((popover, spring_open)) =
        STATUS_ITEM.with(|item| item.borrow().as_ref().map(|i| (i.popover, i.spring_open)))
    else {
        return;
    };
    if !spring_open {
        return;
    }
    unsafe {
        if msg_send_bool(popover, sel(c"isShown")) != 0 {
            msg_send_void_id(popover, sel(c"performClose:"), ptr::null_mut());
        }
    }
    STATUS_ITEM.with(|item| {
        if let Some(i) = item.borrow_mut().as_mut() {
            i.spring_open = false;
        }
    });
}

extern "C" fn prepare_for_drag(_this: Id, _cmd: Sel, _sender: Id) -> Bool {
    1
}

extern "C" fn perform_drag(_this: Id, _cmd: Sel, sender: Id) -> Bool {
    let paths = unsafe { read_dropped_paths(sender) };
    if paths.is_empty() {
        return 0;
    }
    deliver_dropped_files(paths);
    DRAG_TOKEN.with(|t| t.set(t.get() + 1));
    STATUS_ITEM.with(|item| {
        if let Some(i) = item.borrow_mut().as_mut() {
            i.spring_open = false;
            unsafe { msg_send_void_id(i.popover, sel(c"performClose:"), ptr::null_mut()) };
        }
    });
    1
}

unsafe fn read_dropped_paths(sender: Id) -> Vec<String> {
    let mut out = Vec::new();
    if sender.is_null() {
        return out;
    }
    let pasteboard = msg_send_id(sender, sel(c"draggingPasteboard"));
    if pasteboard.is_null() {
        return out;
    }
    let classes = msg_send_id_id(class(c"NSArray"), sel(c"arrayWithObject:"), class(c"NSURL"));
    let urls = msg_send_id_id_id(
        pasteboard,
        sel(c"readObjectsForClasses:options:"),
        classes,
        ptr::null_mut(),
    );
    if urls.is_null() {
        return out;
    }
    let count = msg_send_usize(urls, sel(c"count"));
    for i in 0..count {
        let url = msg_send_id_usize(urls, sel(c"objectAtIndex:"), i);
        if url.is_null() || msg_send_bool(url, sel(c"isFileURL")) == 0 {
            continue;
        }
        let path = msg_send_id(url, sel(c"path"));
        if path.is_null() {
            continue;
        }
        let cptr = msg_send_charptr(path, sel(c"UTF8String"));
        if cptr.is_null() {
            continue;
        }
        out.push(CStr::from_ptr(cptr).to_string_lossy().into_owned());
    }
    out
}

fn deliver_dropped_files(paths: Vec<String>) {
    STATUS_ITEM.with(|item| {
        let Some(window) = item
            .borrow()
            .as_ref()
            .and_then(|item| item.window.upgrade())
        else {
            log::warn!("ignoring dropped files, the window is gone");
            return;
        };
        let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        window.send_files_to_all(paths);
    });
}

/// Show the window when the user opens the app while it is running. AppKit would call
/// `applicationShouldHandleReopen:` on the app's delegate, but that belongs to GTK, which
/// ignores it. So this replaces AppKit's handler for the Apple Event itself.
unsafe fn install_reopen_handler(delegate: Id) {
    const K_CORE_EVENT_CLASS: c_uint = 0x6165_7674; // 'aevt'
    const K_AE_REOPEN_APPLICATION: c_uint = 0x7261_7070; // 'rapp'

    let manager = msg_send_id(
        class(c"NSAppleEventManager"),
        sel(c"sharedAppleEventManager"),
    );
    if manager.is_null() {
        log::warn!(
            "NSAppleEventManager unavailable, opening the app again will not show the window"
        );
        return;
    }
    msg_send_void_id_sel_u32_u32(
        manager,
        sel(c"setEventHandler:andSelector:forEventClass:andEventID:"),
        delegate,
        sel(c"handleReopenEvent:withReplyEvent:"),
        K_CORE_EVENT_CLASS,
        K_AE_REOPEN_APPLICATION,
    );
}

extern "C" fn quit_mousehole(_this: Id, _cmd: Sel, _sender: Id) {
    STATUS_ITEM.with(|item| {
        if let Some(app) = item.borrow().as_ref().and_then(|item| item.app.upgrade()) {
            app.quit();
        }
    });
}

unsafe fn class(name: &CStr) -> Class {
    let class = objc_getClass(name.as_ptr());
    assert!(!class.is_null(), "missing Objective-C class {name:?}");
    class
}

unsafe fn sel(name: &CStr) -> Sel {
    sel_registerName(name.as_ptr())
}

unsafe fn nsstring(value: &CStr) -> Id {
    msg_send_id_ptr(
        class(c"NSString"),
        sel(c"stringWithUTF8String:"),
        value.as_ptr(),
    )
}

#[link(name = "objc")]
extern "C" {
    fn objc_allocateClassPair(superclass: Class, name: *const c_char, extra_bytes: usize) -> Class;
    fn objc_getClass(name: *const c_char) -> Class;
    fn object_getClass(object: Id) -> Class;
    fn object_setClass(object: Id, class: Class) -> Class;
    fn objc_registerClassPair(class: Class);
    fn sel_registerName(name: *const c_char) -> Sel;
    fn class_addMethod(class: Class, name: Sel, imp: *const c_void, types: *const c_char) -> Bool;
}

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

#[link(name = "objc")]
extern "C" {
    #[link_name = "objc_msgSend"]
    fn msg_send_id(receiver: Id, selector: Sel) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_f64(receiver: Id, selector: Sel, value: c_double) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_f64_f64(receiver: Id, selector: Sel, a: c_double, b: c_double) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_void_f64_id(receiver: Id, selector: Sel, a: c_double, b: Id);
    #[link_name = "objc_msgSend"]
    fn msg_send_void_f64(receiver: Id, selector: Sel, value: c_double);
    #[link_name = "objc_msgSend"]
    fn msg_send_void_id_isize(receiver: Id, selector: Sel, a: Id, b: isize);
    #[link_name = "objc_msgSend"]
    fn msg_send_bool_sel(receiver: Id, selector: Sel, value: Sel) -> Bool;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_id_sel_id(receiver: Id, selector: Sel, a: Id, b: Sel, c: Id) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_id_id(receiver: Id, selector: Sel, a: Id, b: Id) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_id_id_id(receiver: Id, selector: Sel, a: Id, b: Id, c: Id) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_id(receiver: Id, selector: Sel, a: Id) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_void_size(receiver: Id, selector: Sel, width: c_double, height: c_double);
    #[link_name = "objc_msgSend"]
    fn msg_send_id_ptr(receiver: Id, selector: Sel, value: *const c_char) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_usize(receiver: Id, selector: Sel, value: usize) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_usize(receiver: Id, selector: Sel) -> usize;
    #[link_name = "objc_msgSend"]
    fn msg_send_void_bool(receiver: Id, selector: Sel, value: Bool);
    #[link_name = "objc_msgSend"]
    fn msg_send_void_id(receiver: Id, selector: Sel, value: Id);
    #[link_name = "objc_msgSend"]
    fn msg_send_bool_usize(receiver: Id, selector: Sel, value: usize) -> Bool;
    #[link_name = "objc_msgSend"]
    fn msg_send_void_id_sel_u32_u32(
        receiver: Id,
        selector: Sel,
        a: Id,
        b: Sel,
        c: c_uint,
        d: c_uint,
    );
    #[link_name = "objc_msgSend"]
    fn msg_send_void_sel(receiver: Id, selector: Sel, value: Sel);
    #[link_name = "objc_msgSend"]
    fn msg_send_void_usize(receiver: Id, selector: Sel, value: usize);
    #[link_name = "objc_msgSend"]
    fn msg_send_void_isize(receiver: Id, selector: Sel, value: isize);
    #[link_name = "objc_msgSend"]
    fn msg_send_bool(receiver: Id, selector: Sel) -> Bool;
    #[link_name = "objc_msgSend"]
    fn msg_send_charptr(receiver: Id, selector: Sel) -> *const c_char;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_rect(receiver: Id, selector: Sel, frame: NsRect) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_void_rect(receiver: Id, selector: Sel, frame: NsRect);
    #[link_name = "objc_msgSend"]
    fn msg_send_show_popover(receiver: Id, selector: Sel, rect: NsRect, view: Id, edge: usize);
    #[link_name = "objc_msgSend"]
    fn msg_send_void_id_point_id(
        receiver: Id,
        selector: Sel,
        item: Id,
        x: c_double,
        y: c_double,
        view: Id,
    );
}
