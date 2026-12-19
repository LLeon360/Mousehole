#![allow(clashing_extern_declarations)]

use std::{
    cell::RefCell,
    ffi::{CStr, CString, c_char, c_double, c_uint, c_void},
    path::PathBuf,
    ptr,
    sync::OnceLock,
};

use adw::prelude::*;
use gtk::{gio, glib};

use crate::window::Window;

type Id = *mut c_void;
type Class = *mut c_void;
type Sel = *mut c_void;
type Bool = i8;

/// `NSRect` / `CGRect` (origin + size, four `CGFloat`s). Declared `#[repr(C)]`
/// and passed *by value* so the compiler applies the correct per-architecture C
/// ABI: on x86_64 a 32-byte struct is classified MEMORY and passed on the stack,
/// whereas on ARM64 it is a homogeneous float aggregate passed in `d0`-`d3`.
/// Decomposing it into four `c_double` arguments only happens to match ARM64 and
/// would corrupt the call on Intel Macs, so we never do that.
#[repr(C)]
#[derive(Clone, Copy)]
struct NsRect {
    x: c_double,
    y: c_double,
    width: c_double,
    height: c_double,
}

struct StatusItem {
    app: glib::WeakRef<adw::Application>,
    window: glib::WeakRef<Window>,
    _hold: gio::ApplicationHoldGuard,
    _delegate: Id,
    _status_item: Id,
    /// The Open/Quit menu, kept so a right/control-click can pop it up now that
    /// the button's primary (left) click is bound to the drop-zone popover
    /// instead of `setMenu:`.
    menu: Id,
    /// The `NSStatusBarButton`, used to anchor the popover and the pop-up menu.
    button: Id,
    /// The tray-anchored file drop zone popover, toggled on left-click.
    popover: Id,
}

thread_local! {
    static STATUS_ITEM: RefCell<Option<StatusItem>> = const { RefCell::new(None) };
}

pub fn setup(app: &adw::Application, window: &Window) {
    log::debug!("macos_status_item::setup entered");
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
            let menu = menu(&[
                menu_item(c"Open Mousehole", c"showMousehole:"),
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
            // Retain so the status item survives autorelease pool drain.
            let status_item = msg_send_id(status_item, sel(c"retain"));

            let button = msg_send_id(status_item, sel(c"button"));
            assert!(!button.is_null(), "NSStatusItem.button was null");
            set_button_image(button);
            msg_send_void_id(button, sel(c"setToolTip:"), nsstring(c"Mousehole"));

            for item in menu_items(menu) {
                msg_send_void_id(item, sel(c"setTarget:"), delegate);
            }

            // Bind the button's action to the delegate rather than using
            // `setMenu:`. A left-click toggles the drop-zone popover; a
            // right/control-click pops the Open/Quit menu (see
            // `status_item_clicked`). `sendActionOn:` makes both mouse buttons
            // fire the action so we can route them ourselves.
            msg_send_void_id(button, sel(c"setTarget:"), delegate);
            msg_send_void_sel(button, sel(c"setAction:"), sel(c"statusItemClicked:"));
            const EVENT_MASK_LEFT_MOUSE_DOWN: usize = 1 << 1;
            const EVENT_MASK_RIGHT_MOUSE_DOWN: usize = 1 << 3;
            msg_send_void_usize(
                button,
                sel(c"sendActionOn:"),
                EVENT_MASK_LEFT_MOUSE_DOWN | EVENT_MASK_RIGHT_MOUSE_DOWN,
            );

            let popover = build_drop_popover();

            install_reopen_handler(delegate);

            log::debug!("macos_status_item ready at {status_item:p}");

            item.replace(Some(StatusItem {
                app: app.downgrade(),
                window: window.downgrade(),
                _hold: hold,
                _delegate: delegate,
                _status_item: status_item,
                menu,
                button,
                popover,
            }));
        }
    });
}

// Prefer a pre-rendered template PNG (black silhouette with alpha) so macOS
// auto-tints the glyph to match the menu bar in light and dark modes.
// Falls back to the full-color icns, then to "LM" text.
unsafe fn set_button_image(button: Id) {
    if let Some(image) = load_menubar_template() {
        msg_send_void_bool(image, sel(c"setTemplate:"), 1);
        msg_send_void_id(button, sel(c"setImage:"), image);
        return;
    }
    if let Some(image) = load_app_icon() {
        msg_send_void_id(button, sel(c"setImage:"), image);
        return;
    }
    log::warn!("no menu bar image available; falling back to text title");
    msg_send_void_id(button, sel(c"setTitle:"), nsstring(c"LM"));
}

unsafe fn load_menubar_template() -> Option<Id> {
    load_resource_image(c"menubar-template", c"png", MENUBAR_ICON_SIZE)
}

unsafe fn load_app_icon() -> Option<Id> {
    load_resource_image(c"icon", c"icns", MENUBAR_ICON_SIZE)
}

unsafe fn load_resource_image(name: &CStr, ext: &CStr, size_pt: c_double) -> Option<Id> {
    let bundle = msg_send_id(class(c"NSBundle"), sel(c"mainBundle"));
    if bundle.is_null() {
        return None;
    }
    let path = msg_send_id_id_id(
        bundle,
        sel(c"pathForResource:ofType:"),
        nsstring(name),
        nsstring(ext),
    );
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
    // Render at menu bar height; 22pt is the full status bar icon height.
    msg_send_void_size(image, sel(c"setSize:"), size_pt, size_pt);
    Some(image)
}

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
        // kAEReopenApplication handler — fires when the user re-launches
        // the .app while it's already running (Finder, `open`, Dock).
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

extern "C" fn handle_reopen_event(_this: Id, _cmd: Sel, _event: Id, _reply: Id) {
    log::debug!("kAEReopenApplication received — presenting main window");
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

// ---------------------------------------------------------------------------
// Tray-anchored file drop zone
//
// A left-click on the status-item button toggles an `NSPopover` whose content
// view is a custom `NSView` dragging destination; dropping file(s) on it hands
// their paths to the existing directed-send path (`Window::send_files_from_tray`
// -> `FrontendRequest::SendFilesTo`), so no new transfer/networking is added.
//
// ---------------------------------------------------------------------------

/// `NSDragOperationCopy` — the operation we advertise/accept for file drops.
const NS_DRAG_OPERATION_COPY: usize = 1;
/// `NSPopoverBehaviorTransient` — the popover closes when the user interacts
/// outside of it, so we don't have to track focus loss ourselves.
const NS_POPOVER_BEHAVIOR_TRANSIENT: isize = 1;
/// `NSRectEdgeMinY` — anchor the popover below the menu-bar button.
const NS_RECT_EDGE_MIN_Y: usize = 1;
/// `NSTextAlignmentCenter`.
const NS_TEXT_ALIGNMENT_CENTER: isize = 2;
/// `NSEventTypeRightMouseDown`.
const NS_EVENT_TYPE_RIGHT_MOUSE_DOWN: usize = 3;
/// `NSEventModifierFlagControl` (control-click == secondary click).
const NS_EVENT_MODIFIER_FLAG_CONTROL: usize = 1 << 18;

const DROP_ZONE_WIDTH: c_double = 260.0;
const DROP_ZONE_HEIGHT: c_double = 140.0;

/// The delegate action bound to the status-item button. Routes a secondary
/// (right/control) click to the Open/Quit menu and a primary click to the
/// drop-zone popover.
extern "C" fn status_item_clicked(_this: Id, _cmd: Sel, _sender: Id) {
    // Copy the raw handles out and drop the `STATUS_ITEM` borrow *before*
    // calling into AppKit: `popUpMenuPositioningItem:` tracks the menu modally
    // and fires the selected item's action (e.g. `showMousehole:` ->
    // `present_window`) synchronously, which re-borrows `STATUS_ITEM` — holding
    // the borrow across that call would panic with a double borrow.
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
            // Pop the existing Open/Quit menu at the button. Using
            // `popUpMenuPositioningItem:atLocation:inView:` avoids re-triggering
            // the button action (which `performClick:` would).
            msg_send_void_id_point_id(
                menu,
                sel(c"popUpMenuPositioningItem:atLocation:inView:"),
                ptr::null_mut(),
                0.0,
                0.0,
                button,
            );
        } else {
            toggle_popover(ns_app, popover, button);
        }
    }
}

unsafe fn toggle_popover(ns_app: Id, popover: Id, button: Id) {
    if msg_send_bool(popover, sel(c"isShown")) != 0 {
        msg_send_void_id(popover, sel(c"performClose:"), ptr::null_mut());
        return;
    }
    // A menu-bar-only (accessory) app is not active by default; activate so the
    // popover can become key and receive the drag session.
    msg_send_void_bool(ns_app, sel(c"activateIgnoringOtherApps:"), 1);
    // A zero positioning rect makes AppKit fall back to `button.bounds`, so the
    // popover anchors to the whole status button (documented `NSZeroRect`
    // behaviour) without us needing a struct-returning `bounds` message.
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

/// Build the popover whose content view is the file drop zone. Retained so it
/// survives the autorelease pool drain, like the status item itself.
unsafe fn build_drop_popover() -> Id {
    let drop_view = new_drop_view();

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
    msg_send_id(popover, sel(c"retain"))
}

/// Create the custom `NSView` dragging destination and register it for file-URL
/// drops, with a centered instructional label.
unsafe fn new_drop_view() -> Id {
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

    // Accept file URLs. `NSPasteboardTypeFileURL` is the UTI string
    // "public.file-url", so we can register it without linking the symbol.
    let types = msg_send_id_id(
        class(c"NSArray"),
        sel(c"arrayWithObject:"),
        nsstring(c"public.file-url"),
    );
    msg_send_void_id(view, sel(c"registerForDraggedTypes:"), types);

    let label = make_drop_label(c"Drop a file here to send it to the connected machine");
    msg_send_void_id(view, sel(c"addSubview:"), label);
    view
}

unsafe fn make_drop_label(text: &CStr) -> Id {
    let label = msg_send_id(
        msg_send_id(class(c"NSTextField"), sel(c"alloc")),
        sel(c"init"),
    );
    msg_send_void_id(label, sel(c"setStringValue:"), nsstring(text));
    msg_send_void_bool(label, sel(c"setEditable:"), 0);
    msg_send_void_bool(label, sel(c"setSelectable:"), 0);
    msg_send_void_bool(label, sel(c"setBezeled:"), 0);
    msg_send_void_bool(label, sel(c"setDrawsBackground:"), 0);
    msg_send_void_isize(label, sel(c"setAlignment:"), NS_TEXT_ALIGNMENT_CENTER);
    // A wrapping label centered in the popover content.
    msg_send_void_rect(
        label,
        sel(c"setFrame:"),
        NsRect {
            x: 16.0,
            y: 40.0,
            width: DROP_ZONE_WIDTH - 32.0,
            height: DROP_ZONE_HEIGHT - 80.0,
        },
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

        // NSDraggingDestination informal-protocol methods. `Q` == NSUInteger
        // (NSDragOperation), `c` == BOOL.
        class_addMethod(
            class,
            sel(c"draggingEntered:"),
            dragging_entered as *const c_void,
            c"Q@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"draggingUpdated:"),
            dragging_entered as *const c_void,
            c"Q@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"prepareForDragOperation:"),
            prepare_for_drag as *const c_void,
            c"c@:@".as_ptr(),
        );
        class_addMethod(
            class,
            sel(c"performDragOperation:"),
            perform_drag as *const c_void,
            c"c@:@".as_ptr(),
        );
        objc_registerClassPair(class);
        class as usize
    }) as Class
}

extern "C" fn dragging_entered(_this: Id, _cmd: Sel, _sender: Id) -> usize {
    NS_DRAG_OPERATION_COPY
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
    // Close the popover now that the drop has been handled.
    STATUS_ITEM.with(|item| {
        if let Some(popover) = item.borrow().as_ref().map(|i| i.popover) {
            unsafe { msg_send_void_id(popover, sel(c"performClose:"), ptr::null_mut()) };
        }
    });
    1
}

/// Read file paths from the drag pasteboard via `readObjectsForClasses:`
/// (`[NSURL]`), keeping only file URLs.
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
            log::warn!(
                "tray drop with no live window; dropping {} path(s)",
                paths.len()
            );
            return;
        };
        let paths: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        log::debug!(
            "tray drop: sending {} file(s) to connected peers",
            paths.len()
        );
        window.send_files_from_tray(paths);
    });
}

// Register the status-item delegate as the handler for the
// kAEReopenApplication Apple Event ('aevt'/'rapp'). NSApplication
// installs a default handler at -finishLaunching that just delegates to
// applicationShouldHandleReopen:hasVisibleWindows: — which is a no-op
// here because GApplication owns NSApp's delegate. Replacing it lets us
// re-present the window when the user double-clicks the .app while
// we're already running.
unsafe fn install_reopen_handler(delegate: Id) {
    const K_CORE_EVENT_CLASS: c_uint = 0x6165_7674; // 'aevt'
    const K_AE_REOPEN_APPLICATION: c_uint = 0x7261_7070; // 'rapp'

    let manager = msg_send_id(
        class(c"NSAppleEventManager"),
        sel(c"sharedAppleEventManager"),
    );
    if manager.is_null() {
        log::warn!("NSAppleEventManager unavailable; re-launch will not re-open window");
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
    fn msg_send_id_id_sel_id(receiver: Id, selector: Sel, a: Id, b: Sel, c: Id) -> Id;
    #[link_name = "objc_msgSend"]
    fn msg_send_id_id_id(receiver: Id, selector: Sel, a: Id, b: Id) -> Id;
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
