//! The small window next to the icon, which shows a text and can take files that are dropped on it.
//!
//! This is a plain Win32 window because GTK cannot do what it needs. GTK activates a window when
//! it shows it, which would take the keyboard away from the program the user works in. It also
//! does not let a program choose the position, and its process does not know the scale of each
//! screen.

use std::cell::{Cell, RefCell};
use std::ffi::{OsString, c_void};
use std::mem::size_of;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;
use windows::Win32::Foundation::{
    COLORREF, HWND, LPARAM, LRESULT, POINT, POINTL, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontIndirectW, CreatePen,
    CreateSolidBrush, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FillRect, FrameRect, GetDC, GetMonitorInfoW,
    GetStockObject, HALFTONE, HDC, HFONT, HMONITOR, InvalidateRect, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, MonitorFromRect, NULL_BRUSH,
    PAINTSTRUCT, PS_DASH, ReleaseDC, RoundRect, SRCCOPY, SelectObject, SetBkMode, SetBrushOrgEx,
    SetStretchBltMode, SetTextColor, StretchBlt, TRANSPARENT, UpdateWindow,
};
use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Ole::{
    CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl,
    OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium, RevokeDragDrop,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor,
    MDT_EFFECTIVE_DPI, SetThreadDpiAwarenessContext, SystemParametersInfoForDpi,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_DROPSHADOW, CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect, GetCursorPos,
    GetSystemMetrics, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE,
    NONCLIENTMETRICSW, RegisterClassW, SM_SWAPBUTTON, SPI_GETCLIENTAREAANIMATION,
    SPI_GETNONCLIENTMETRICS, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetLayeredWindowAttributes, SetWindowPos,
    SetWindowTextW, SystemParametersInfoW, WM_CLOSE, WM_DISPLAYCHANGE, WM_DPICHANGED,
    WM_ERASEBKGND, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_PAINT, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{HSTRING, Ref, Result, implement, w};

use crate::tray::placement::{Rect, place, scale};

// In the units of a screen that is not scaled.
const MIN_WIDTH: i32 = 320;
const MAX_WIDTH: i32 = 460;
/// Room to aim at with a file.
const MIN_AREA_HEIGHT: i32 = 120;
const PADDING: i32 = 20;
const GAP: i32 = 8;

/// How long the card takes to open or close.
const TRANSITION: Duration = Duration::from_millis(180);
const FRAME: Duration = Duration::from_millis(10);
/// The size and the opacity at which it appears and disappears, as parts of the full ones.
const START_SIZE: f64 = 0.9;
const START_OPACITY: f64 = 0.3;

pub enum CardEvent {
    Clicked,
    Dropped(Vec<PathBuf>),
    /// The screens changed, so it may be in the wrong place now.
    ScreensChanged,
}

#[derive(Clone, Default)]
pub struct Content {
    pub text: String,
    /// Draw it as a place to drop files on.
    pub is_area: bool,
    pub accepts_files: bool,
    pub dark: bool,
}

/// What the window draws. It is drawn in full size and then scaled to the size that the window has
/// while it opens or closes.
#[derive(Clone, Default)]
struct Shown {
    content: Content,
    dpi: u32,
    size: (i32, i32),
}

thread_local! {
    // The window procedure reads these. There is only one card.
    static CONTENT: RefCell<Shown> = RefCell::default();
    static EVENTS: RefCell<Option<async_channel::Sender<CardEvent>>> =
        const { RefCell::new(None) };
}

/// Windows only calls this code while the thread waits for messages or calls Windows itself, and
/// neither happens while `EVENTS` or `CONTENT` is borrowed.
fn send(event: CardEvent) {
    EVENTS.with_borrow(|events| {
        if let Some(events) = events {
            let _ = events.try_send(event);
        }
    });
}

/// While this exists, Windows takes and returns real pixels of every screen, and a new window
/// keeps working with them. The process of GTK uses the scale of the main screen for all of them.
struct RealPixels(DPI_AWARENESS_CONTEXT);

impl RealPixels {
    fn new() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for RealPixels {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

/// Call `f`, which asks Windows for a position, so that it gets one in real pixels.
pub fn in_real_pixels<T>(f: impl FnOnce() -> T) -> T {
    let _pixels = RealPixels::new();
    f()
}

/// Whether the button that drags is pressed, also if another program has the focus. Windows
/// always says no while a program that runs as administrator has it.
pub fn button_pressed() -> bool {
    unsafe {
        // `GetAsyncKeyState` does not know that a left-handed user swapped the buttons.
        let button = if GetSystemMetrics(SM_SWAPBUTTON) == 0 {
            VK_LBUTTON
        } else {
            VK_RBUTTON
        };
        GetAsyncKeyState(i32::from(button.0)) < 0
    }
}

pub fn pointer_position() -> Option<(i32, i32)> {
    let _pixels = RealPixels::new();
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

/// The window, which grows and fades in when it opens, and the other way round when it closes.
struct Transition {
    hwnd: HWND,
    /// Where the window is once it is open.
    place: Cell<Rect>,
    /// How far it is open, from 0 (hidden) to 1.
    progress: Cell<f64>,
    opening: Cell<bool>,
    running: Cell<bool>,
}

impl Transition {
    /// Open or close. If the window is already on its way, it continues from where it is.
    fn start(self: &Rc<Self>, open: bool) {
        self.opening.set(open);
        let end = if open { 1.0 } else { 0.0 };
        if !animations_enabled() {
            self.progress.set(end);
        }
        self.draw();
        if self.running.get() || self.progress.get() == end {
            return;
        }
        self.running.set(true);
        let this = Rc::downgrade(self);
        let mut last = glib::monotonic_time();
        glib::timeout_add_local(FRAME, move || {
            let Some(this) = this.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let now = glib::monotonic_time();
            let part = (now - last) as f64 / TRANSITION.as_micros() as f64;
            last = now;
            let progress = advance(this.progress.get(), part, this.opening.get());
            this.progress.set(progress);
            this.draw();
            if progress == if this.opening.get() { 1.0 } else { 0.0 } {
                this.running.set(false);
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
    }

    fn draw(&self) {
        let _pixels = RealPixels::new();
        let progress = self.progress.get();
        if progress == 0.0 && !self.opening.get() {
            // Not `ShowWindow`: the first call of a process can do what the program that started
            // it asked for instead.
            let flags = SWP_HIDEWINDOW | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER;
            let _ = unsafe { SetWindowPos(self.hwnd, None, 0, 0, 0, 0, flags) };
            return;
        }
        let (rect, opacity) = frame(self.place.get(), progress);
        let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
        let flags = SWP_NOACTIVATE | SWP_SHOWWINDOW;
        unsafe {
            let _ = SetLayeredWindowAttributes(self.hwnd, COLORREF(0), opacity, LWA_ALPHA);
            let top = Some(HWND_TOPMOST);
            if let Err(e) = SetWindowPos(self.hwnd, top, rect.left, rect.top, width, height, flags)
            {
                log::warn!("could not show the note next to the icon: {e}");
            }
            let _ = InvalidateRect(Some(self.hwnd), None, false);
            // Paint at once, so that the old picture is not seen in the new size.
            let _ = UpdateWindow(self.hwnd);
        }
    }
}

fn advance(progress: f64, part: f64, opening: bool) -> f64 {
    let change = if opening { part } else { -part };
    (progress + change).clamp(0.0, 1.0)
}

/// Where the window is and how opaque, when it is on its way to `place`. It slows down towards
/// the full size, and leaves it slowly when it closes.
fn frame(place: Rect, progress: f64) -> (Rect, u8) {
    let eased = 1.0 - (1.0 - progress).powi(3);
    let between = |start: f64| start + (1.0 - start) * eased;
    let inset =
        |length: i32| (f64::from(length) * (1.0 - between(START_SIZE)) / 2.0).round() as i32;
    let x = inset(place.right - place.left);
    let y = inset(place.bottom - place.top);
    let rect = Rect {
        left: place.left + x,
        top: place.top + y,
        right: place.right - x,
        bottom: place.bottom - y,
    };
    (rect, (255.0 * between(START_OPACITY)).round() as u8)
}

/// Windows lets the user turn off animations, in the accessibility settings.
fn animations_enabled() -> bool {
    let mut enabled = windows::core::BOOL(1);
    let _ = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut enabled).cast::<c_void>()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    enabled.as_bool()
}

pub struct Card {
    /// `None` only while the window is being created.
    window: Option<Rc<Transition>>,
}

impl Card {
    /// The thread has to run the GTK main loop, which also delivers the messages of this window.
    pub fn new(events: async_channel::Sender<CardEvent>) -> Result<Self> {
        let _pixels = RealPixels::new();
        unsafe {
            OleInitialize(None)?;
            // From here on, `drop` undoes what was done.
            let mut card = Self { window: None };
            let instance = GetModuleHandleW(None)?;
            let class = w!("mousehole-card");
            // Fails if it exists already, and then the window can be created too.
            RegisterClassW(&WNDCLASSW {
                style: CS_DROPSHADOW,
                lpfnWndProc: Some(window_procedure),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class,
                ..Default::default()
            });
            let hwnd = CreateWindowExW(
                // no taskbar button, not in Alt+Tab, never the active window, can be transparent
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED,
                class,
                w!("Mousehole"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            card.window = Some(Rc::new(Transition {
                hwnd,
                place: Cell::default(),
                progress: Cell::new(0.0),
                opening: Cell::new(false),
                running: Cell::new(false),
            }));
            let corners = DWMWCP_ROUND;
            // Windows 10 does not know this and keeps the corners square.
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                (&raw const corners).cast(),
                size_of_val(&corners) as u32,
            );
            let target: IDropTarget = DropTarget {
                accepts: Cell::new(false),
            }
            .into();
            RegisterDragDrop(hwnd, &target)?;
            EVENTS.set(Some(events));
            Ok(card)
        }
    }

    /// Show `content` next to the icon, without taking the focus.
    pub fn show(&self, content: Content, icon: Option<Rect>) {
        let Some(window) = &self.window else {
            return;
        };
        let _pixels = RealPixels::new();
        let (work_area, dpi) = screen_of(icon);
        let (width, height) = card_size(&content, dpi);
        let (left, top) = place(icon, work_area, (width, height), scale(GAP, dpi));
        window.place.set(Rect {
            left,
            top,
            right: left + width,
            bottom: top + height,
        });
        let title = HSTRING::from(&content.text);
        CONTENT.set(Shown {
            content,
            dpi,
            size: (width, height),
        });
        // read by screen readers
        let _ = unsafe { SetWindowTextW(window.hwnd, &title) };
        window.start(true);
    }

    pub fn hide(&self) {
        if let Some(window) = &self.window {
            window.start(false);
        }
    }

    pub fn contains(&self, (x, y): (i32, i32)) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.place.get().contains(x, y))
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        EVENTS.set(None);
        unsafe {
            if let Some(window) = self.window.take() {
                let _ = RevokeDragDrop(window.hwnd);
                let _ = DestroyWindow(window.hwnd);
            }
            OleUninitialize();
        }
    }
}

fn from_win32(rect: RECT) -> Rect {
    Rect {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

/// The work area and the dots per inch of the screen with the icon, or of the main screen.
fn screen_of(icon: Option<Rect>) -> (Rect, u32) {
    unsafe {
        let monitor: HMONITOR = match icon {
            Some(icon) => {
                let rect = RECT {
                    left: icon.left,
                    top: icon.top,
                    right: icon.right,
                    bottom: icon.bottom,
                };
                MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST)
            }
            None => MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY),
        };
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            log::warn!("could not get the size of the screen");
        }
        let (mut dpi, mut dpi_y) = (96, 96);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() {
            dpi = 96;
        }
        (from_win32(info.rcWork), dpi)
    }
}

/// The font of message boxes, in the size the user chose.
fn message_font(dpi: u32) -> HFONT {
    let mut metrics = NONCLIENTMETRICSW {
        cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
        ..Default::default()
    };
    unsafe {
        // If this fails, the font is the default one of `CreateFontIndirectW`.
        let _ = SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some((&raw mut metrics).cast::<c_void>()),
            0,
            dpi,
        );
        CreateFontIndirectW(&metrics.lfMessageFont)
    }
}

const TEXT_FORMAT: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_WORDBREAK.0 | DT_NOPREFIX.0);

fn text_size(dc: HDC, text: &str, max_width: i32) -> SIZE {
    let mut text: Vec<u16> = text.encode_utf16().collect();
    let mut rect = RECT {
        right: max_width,
        ..Default::default()
    };
    unsafe { DrawTextW(dc, &mut text, &mut rect, TEXT_FORMAT | DT_CALCRECT) };
    SIZE {
        cx: rect.right - rect.left,
        cy: rect.bottom - rect.top,
    }
}

/// A word that is too long for the usual width, such as a long shortcut, makes the card wider.
fn card_size(content: &Content, dpi: u32) -> (i32, i32) {
    let padding = 2 * scale(PADDING, dpi);
    let min_width = scale(MIN_WIDTH, dpi);
    let text = unsafe {
        let dc = GetDC(None);
        let font = message_font(dpi);
        let previous = SelectObject(dc, font.into());
        let size = text_size(dc, &content.text, min_width - padding);
        SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
        ReleaseDC(None, dc);
        size
    };
    let min_height = if content.is_area {
        scale(MIN_AREA_HEIGHT, dpi)
    } else {
        0
    };
    (
        (text.cx + padding).clamp(min_width, scale(MAX_WIDTH, dpi)),
        (text.cy + padding).max(min_height),
    )
}

fn paint(dc: HDC, card: RECT, content: &Content, dpi: u32) {
    let gray = |level: u32| COLORREF(level << 16 | level << 8 | level);
    let (background, border, dashes, text_color) = if content.dark {
        (gray(0x2d), gray(0x50), gray(0x90), gray(0xff))
    } else {
        (gray(0xfb), gray(0xc8), gray(0x80), gray(0x1a))
    };
    unsafe {
        let brush = CreateSolidBrush(background);
        FillRect(dc, &card, brush);
        let _ = DeleteObject(brush.into());
        let brush = CreateSolidBrush(border);
        FrameRect(dc, &card, brush);
        let _ = DeleteObject(brush.into());
        SetBkMode(dc, TRANSPARENT);

        if content.is_area {
            let inset = scale(PADDING / 2, dpi);
            let round = scale(12, dpi);
            let pen = CreatePen(PS_DASH, 1, dashes);
            let previous_pen = SelectObject(dc, pen.into());
            let previous_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
            let _ = RoundRect(
                dc,
                card.left + inset,
                card.top + inset,
                card.right - inset,
                card.bottom - inset,
                round,
                round,
            );
            SelectObject(dc, previous_brush);
            SelectObject(dc, previous_pen);
            let _ = DeleteObject(pen.into());
        }

        let font = message_font(dpi);
        let previous = SelectObject(dc, font.into());
        SetTextColor(dc, text_color);
        let padding = scale(PADDING, dpi);
        let width = card.right - card.left - 2 * padding;
        let height = text_size(dc, &content.text, width).cy;
        let top = card.top + (card.bottom - card.top - height) / 2;
        let mut rect = RECT {
            left: card.left + padding,
            top,
            right: card.right - padding,
            bottom: top + height,
        };
        let mut text: Vec<u16> = content.text.encode_utf16().collect();
        DrawTextW(dc, &mut text, &mut rect, TEXT_FORMAT);
        SelectObject(dc, previous);
        let _ = DeleteObject(font.into());
    }
}

/// Draws the card in full size in memory, and copies it to the size of the window.
fn paint_scaled(dc: HDC, window: RECT, shown: &Shown) {
    let (width, height) = shown.size;
    let full = RECT {
        right: width,
        bottom: height,
        ..Default::default()
    };
    unsafe {
        let memory = CreateCompatibleDC(Some(dc));
        let bitmap = CreateCompatibleBitmap(dc, width, height);
        let previous = SelectObject(memory, bitmap.into());
        paint(memory, full, &shown.content, shown.dpi);
        // averages the pixels, so that the text stays smooth
        SetStretchBltMode(dc, HALFTONE);
        let _ = SetBrushOrgEx(dc, 0, 0, None);
        let (right, bottom) = (window.right, window.bottom);
        let _ = StretchBlt(
            dc,
            0,
            0,
            right,
            bottom,
            Some(memory),
            0,
            0,
            width,
            height,
            SRCCOPY,
        );
        SelectObject(memory, previous);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
    }
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => unsafe {
            let shown = CONTENT.with_borrow(Clone::clone);
            let mut painting = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut painting);
            let mut card = RECT::default();
            if GetClientRect(hwnd, &mut card).is_ok() {
                paint_scaled(dc, card, &shown);
            }
            let _ = EndPaint(hwnd, &painting);
            LRESULT(0)
        },
        // `WM_PAINT` covers everything.
        WM_ERASEBKGND => LRESULT(1),
        // A click does not take the focus from the program the user works in.
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        // By default, `WM_CLOSE` destroys the window, which is needed again later.
        WM_LBUTTONUP | WM_CLOSE => {
            send(CardEvent::Clicked);
            LRESULT(0)
        }
        // `Card::show` already chose the size for the screen it moves the window to.
        WM_DPICHANGED => LRESULT(0),
        WM_DISPLAYCHANGE => {
            send(CardEvent::ScreensChanged);
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// Takes files and nothing else. It only ever copies, so the program that they come from does not
/// remove them.
#[implement(IDropTarget)]
struct DropTarget {
    /// Whether what is being dragged over the card now can be dropped.
    accepts: Cell<bool>,
}

const FILES: FORMATETC = FORMATETC {
    cfFormat: CF_HDROP.0,
    ptd: std::ptr::null_mut(),
    dwAspect: DVASPECT_CONTENT.0,
    lindex: -1,
    tymed: TYMED_HGLOBAL.0 as u32,
};

impl DropTarget {
    /// `effect` holds what the source allows and receives what would happen here.
    unsafe fn answer(&self, effect: *mut DROPEFFECT) {
        unsafe {
            if self.accepts.get() && (*effect).contains(DROPEFFECT_COPY) {
                *effect = DROPEFFECT_COPY;
            } else {
                *effect = DROPEFFECT_NONE;
            }
        }
    }
}

impl IDropTarget_Impl for DropTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let wanted = CONTENT.with_borrow(|shown| shown.content.accepts_files);
        let files = data
            .as_ref()
            .is_some_and(|data| unsafe { data.QueryGetData(&FILES) }.is_ok());
        self.accepts.set(wanted && files);
        unsafe { self.answer(effect) };
        Ok(())
    }

    fn DragOver(
        &self,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        unsafe { self.answer(effect) };
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.accepts.set(false);
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<'_, IDataObject>,
        _keys: MODIFIERKEYS_FLAGS,
        _point: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        unsafe { self.answer(effect) };
        if !self.accepts.take() {
            return Ok(());
        }
        // The program that the files come from waits until this returns, so sending is left to
        // the main loop.
        match data.ok().and_then(|data| unsafe { dropped_files(data) }) {
            Ok(files) if !files.is_empty() => send(CardEvent::Dropped(files)),
            Ok(_) => unsafe { *effect = DROPEFFECT_NONE },
            Err(e) => {
                log::warn!("could not read the dropped files: {e}");
                unsafe { *effect = DROPEFFECT_NONE };
            }
        }
        Ok(())
    }
}

unsafe fn dropped_files(data: &IDataObject) -> Result<Vec<PathBuf>> {
    unsafe {
        let mut medium = data.GetData(&FILES)?;
        let list = HDROP(medium.u.hGlobal.0);
        let count = DragQueryFileW(list, u32::MAX, None);
        let files = (0..count)
            .map(|index| {
                let length = DragQueryFileW(list, index, None) as usize;
                // with room for the zero at the end
                let mut name = vec![0; length + 1];
                let length = DragQueryFileW(list, index, Some(&mut name)) as usize;
                PathBuf::from(OsString::from_wide(&name[..length]))
            })
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        ReleaseStgMedium(&mut medium);
        Ok(files)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateDIBSection, DIB_RGB_COLORS, GdiFlush,
    };
    use windows::Win32::System::Ole::DROPEFFECT_MOVE;
    use windows::Win32::UI::Shell::{BHID_DataObject, IShellItem, SHCreateItemFromParsingName};

    /// Draws a card into memory and returns its size and pixels, each as 0xRRGGBB.
    fn draw(content: &Content, dpi: u32) -> (i32, i32, Vec<u32>) {
        let (width, height) = card_size(content, dpi);
        unsafe {
            let dc = CreateCompatibleDC(None);
            let format = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width,
                    biHeight: -height, // the first row is at the top
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(dc), &format, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let previous = SelectObject(dc, bitmap.into());
            let card = RECT {
                right: width,
                bottom: height,
                ..Default::default()
            };
            paint(dc, card, content, dpi);
            let _ = GdiFlush();
            let pixels =
                std::slice::from_raw_parts(bits.cast::<u32>(), (width * height) as usize).to_vec();
            SelectObject(dc, previous);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(dc);
            (width, height, pixels)
        }
    }

    #[test]
    fn text_is_drawn_inside_the_padding() {
        let content = Content {
            text: "Controlling laptop\nPress LeftCtrl+LeftShift+LeftWin+LeftAlt to return".into(),
            ..Default::default()
        };
        for dpi in [96, 144, 192] {
            let (width, height, pixels) = draw(&content, dpi);
            let padding = scale(PADDING, dpi);
            let mut text = 0;
            for y in 1..height - 1 {
                for x in 1..width - 1 {
                    if pixels[(y * width + x) as usize] & 0xff_ffff == 0xfb_fbfb {
                        continue;
                    }
                    assert!((padding..width - padding).contains(&x), "{x} at {dpi}");
                    assert!((padding..height - padding).contains(&y), "{y} at {dpi}");
                    text += 1;
                }
            }
            assert!(text > 100);
        }
    }

    /// Drags `file` over the target and drops it, as another program would, and returns the
    /// effects that it was told before and after the drop.
    fn drop_file(file: &std::path::Path, allowed: DROPEFFECT) -> (DROPEFFECT, DROPEFFECT) {
        let keys = MODIFIERKEYS_FLAGS(0);
        let point = POINTL::default();
        unsafe {
            let name = HSTRING::from(file);
            let item: IShellItem = SHCreateItemFromParsingName(&name, None).unwrap();
            let data: IDataObject = item.BindToHandler(None, &BHID_DataObject).unwrap();
            let target: IDropTarget = DropTarget {
                accepts: Cell::new(false),
            }
            .into();
            let (mut entered, mut dropped) = (allowed, allowed);
            target.DragEnter(&data, keys, point, &mut entered).unwrap();
            target.Drop(&data, keys, point, &mut dropped).unwrap();
            (entered, dropped)
        }
    }

    #[test]
    fn dropped_files_are_reported_and_only_copied() {
        let file = std::env::temp_dir().join(format!("mousehole ü日 {}.txt", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        unsafe { OleInitialize(None) }.unwrap();
        let (events_tx, events_rx) = async_channel::unbounded();
        EVENTS.set(Some(events_tx));
        let show = |accepts_files| {
            let content = Content {
                accepts_files,
                ..Default::default()
            };
            CONTENT.set(Shown {
                content,
                ..Default::default()
            });
        };
        let all = DROPEFFECT_COPY | DROPEFFECT_MOVE;

        show(false);
        assert_eq!(drop_file(&file, all), (DROPEFFECT_NONE, DROPEFFECT_NONE));
        assert!(events_rx.is_empty());

        show(true);
        assert_eq!(drop_file(&file, all), (DROPEFFECT_COPY, DROPEFFECT_COPY));
        let Ok(CardEvent::Dropped(files)) = events_rx.try_recv() else {
            panic!("no files");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].file_name(), file.file_name());
        assert!(files[0].is_absolute());

        unsafe { OleUninitialize() };
        std::fs::remove_file(&file).unwrap();
    }

    #[test]
    fn opens_to_its_place_and_closes_again() {
        let place = Rect {
            left: -400,
            top: 100,
            right: 0,
            bottom: 300,
        };
        let (rect, opacity) = frame(place, 0.0);
        assert_eq!((rect.left, rect.right), (-380, -20));
        assert_eq!((rect.top, rect.bottom), (110, 290));
        assert_eq!(opacity, 77);
        let (rect, opacity) = frame(place, 1.0);
        assert_eq!((rect.left, rect.right), (-400, 0));
        assert_eq!((rect.top, rect.bottom), (100, 300));
        assert_eq!(opacity, 255);

        assert_eq!(advance(0.9, 0.3, true), 1.0);
        assert_eq!(advance(0.1, 0.3, false), 0.0);
    }

    #[test]
    fn size_follows_the_text_and_the_scale() {
        let area = Content {
            text: "Drop".into(),
            is_area: true,
            ..Default::default()
        };
        assert_eq!(card_size(&area, 96), (MIN_WIDTH, MIN_AREA_HEIGHT));
        assert_eq!(card_size(&area, 192), (2 * MIN_WIDTH, 2 * MIN_AREA_HEIGHT));
        let long = Content {
            text: "x".repeat(500),
            ..Default::default()
        };
        assert_eq!(card_size(&long, 96).0, MAX_WIDTH);
    }
}
