//! The icon in the notification area of Windows, next to the clock, where the
//! hidden icons are too.
//!
//! As in Spotify, closing the window only hides it and the music goes on. A
//! click on the icon brings the window back, and its menu has what a listener
//! needs without the window. Without an icon, closing the window ends the app.
//!
//! The taskbar belongs to Explorer, which may keep everybody waiting that talks
//! to it. So the icon lives on a thread of its own. The app tells it what is
//! playing, and asks for the [`Order`]s of the listener.

use crate::NAME;
use crate::language::say;
use crate::models::SavedTrack;
use anyhow::{Context, Result};
use base64::prelude::{BASE64_STANDARD, Engine};
use smol_str::{SmolStr, format_smolstr};
use std::cell::Cell;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut, without_provenance};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent};
use windows_sys::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::core::{PCWSTR, w};

/// What the listener wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    Show,
    PlayOrPause,
    Next,
    Previous,
    Quit,
}

/// Whoever starts the app while it runs wants its window, which may be hidden.
/// Two processes would also overwrite each other's library, so there is one for
/// each folder, and the others only call it.
pub struct Calls(OwnedHandle);

impl Calls {
    /// Returns `None` if the app runs already. Its window comes to the front.
    pub fn first(dir: &Path) -> Option<Self> {
        // The name must not depend on how somebody writes the way to the folder.
        let there = std::fs::create_dir_all(dir).and_then(|()| dir.canonicalize());
        let dir = there.as_deref().unwrap_or(dir).as_os_str();
        let digest = ring::digest::digest(&ring::digest::SHA256, dir.as_encoded_bytes());
        let name = format!("Local\\{NAME} {}", BASE64_STANDARD.encode(digest));
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name ends with a zero. Nobody else closes the handles.
        unsafe {
            let mut event = CreateEventW(null(), 0, 0, name.as_ptr());
            let error = io::Error::last_os_error();
            if event.is_null() {
                // It runs with the rights of an administrator.
                log::warn!("whether the app runs already: {error}");
                event = CreateEventW(null(), 0, 0, null());
            }
            let calls = Self(OwnedHandle::from_raw_handle(event));
            if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Some(calls);
            }
            // The last click started this process, so only this one may come to
            // the front. It lets the other one do so.
            AllowSetForegroundWindow(ASFW_ANY);
            SetEvent(calls.0.as_raw_handle());
        }
        None
    }
}

/// What the app lets the icon know.
#[derive(Default)]
struct Shown {
    track: Option<Arc<SavedTrack>>,
    playing: bool,
    /// Whether the song can be played or paused at the moment.
    ready: bool,
}

#[derive(Default)]
struct Shared {
    shown: Mutex<Shown>,
    /// Whether the taskbar has the icon.
    there: AtomicBool,
}

/// The icon is gone when this is.
pub struct Tray {
    shared: Arc<Shared>,
    orders: Receiver<Order>,
    /// The hidden window of the icon and its thread. Tests have none.
    icon: Option<(HWND, JoinHandle<()>)>,
}

impl Tray {
    pub fn new(calls: Calls, ctx: egui::Context) -> Result<Self> {
        let shared = Arc::<Shared>::default();
        let (sender, orders) = channel();
        let (opened, window) = channel();
        let theirs = Arc::clone(&shared);
        let thread = std::thread::Builder::new().name("tray".into());
        let thread = thread.spawn(move || {
            // SAFETY: this only gives a name a number.
            let new_taskbar = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
            let icon = Icon {
                window: open_window(),
                new_taskbar,
                picture: Cell::new(null_mut()),
                shared: theirs,
                orders: sender,
                ctx,
            };
            // Other threads may only send messages to it.
            let _ = opened.send(icon.window as usize);
            if !icon.window.is_null() {
                icon.run(&calls);
            }
        });
        let thread = thread.context("start the thread of the icon")?;
        let window = window.recv().unwrap_or_default() as HWND;
        anyhow::ensure!(!window.is_null(), "the icon has no window");
        Ok(Self {
            shared,
            orders,
            icon: Some((window, thread)),
        })
    }

    /// Whether the listener has an icon to come back to.
    pub fn is_there(&self) -> bool {
        self.shared.there.load(Ordering::Relaxed)
    }

    /// What the listener has chosen since the last time, one after the other.
    pub fn poll(&self) -> Option<Order> {
        self.orders.try_recv().ok()
    }

    /// Say what the icon should tell. This is nothing new most of the time.
    pub fn tell(&self, track: Option<&Arc<SavedTrack>>, playing: bool, ready: bool) {
        let mut shown = self.shared.shown.lock().unwrap();
        (shown.playing, shown.ready) = (playing, ready);
        if shown.track.as_ref().map(Arc::as_ptr) != track.map(Arc::as_ptr) {
            shown.track = track.map(Arc::clone);
            self.post(NEWS);
        }
    }

    fn post(&self, message: u32) {
        if let Some((window, _)) = &self.icon {
            // SAFETY: the window lasts as long as this does.
            unsafe { PostMessageW(*window, message, 0, 0) };
        }
    }

    /// Nobody sees this one. `there` is whether the taskbar has taken it.
    #[cfg(test)]
    pub(crate) fn fake(there: bool) -> (Self, Sender<Order>) {
        let (sender, orders) = channel();
        let tray = Self {
            shared: Arc::default(),
            orders,
            icon: None,
        };
        tray.shared.there.store(there, Ordering::Relaxed);
        (tray, sender)
    }

    /// The song, whether it plays, and whether it can be played or paused.
    #[cfg(test)]
    pub(crate) fn told(&self) -> (String, bool, bool) {
        let shown = self.shared.shown.lock().unwrap();
        let title = shown.track.as_ref().map(|track| track.title.to_string());
        (title.unwrap_or_default(), shown.playing, shown.ready)
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.post(END);
        if let Some((_, thread)) = self.icon.take() {
            // Explorer would show the icon of a process that has ended.
            let _ = thread.join();
        }
    }
}

/// The taskbar has something to say about the icon.
const CLICK: u32 = WM_APP;
/// The app has.
const NEWS: u32 = WM_APP + 1;
/// The app needs the icon no longer.
const END: u32 = WM_APP + 2;
/// The icon was chosen with the keyboard.
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

/// What belongs to the thread of the icon.
struct Icon {
    window: HWND,
    /// Explorer says this to everybody when it starts.
    new_taskbar: u32,
    /// In the size of the taskbar.
    picture: Cell<HICON>,
    shared: Arc<Shared>,
    orders: Sender<Order>,
    ctx: egui::Context,
}

/// Never visible. Windows that belong to nobody, as here, are the only ones to
/// hear about a new taskbar.
fn open_window() -> HWND {
    const CLASS: PCWSTR = w!("Sonzeira tray");
    // SAFETY: `answer` knows what to do with every message, and the rest are
    // constants.
    unsafe {
        let program = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(answer),
            hInstance: program,
            lpszClassName: CLASS,
            ..Default::default()
        };
        RegisterClassW(&class);
        let nobody = null_mut();
        CreateWindowExW(
            0,
            CLASS,
            null(),
            0,
            0,
            0,
            0,
            0,
            nobody,
            null_mut(),
            program,
            null(),
        )
    }
}

unsafe extern "system" fn answer(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: `run` leaves the icon there, and is only over when the window is.
    let icon = unsafe { (GetWindowLongPtrW(window, GWLP_USERDATA) as *const Icon).as_ref() };
    match (icon, message) {
        (Some(icon), CLICK) => match lparam as u32 & 0xffff {
            NIN_SELECT | NIN_KEYSELECT => icon.order(Order::Show),
            // On a screen to the left of the first one, x is negative.
            WM_CONTEXTMENU => icon.open_menu(wparam as i16, (wparam >> 16) as i16),
            _ => {}
        },
        (Some(icon), NEWS) => _ = icon.send(NIM_MODIFY),
        // Somebody closes all windows of the app, also those that are hidden.
        (Some(icon), WM_CLOSE) => icon.order(Order::Quit),
        // SAFETY: the window belongs to this thread.
        (Some(_), END) => _ = unsafe { DestroyWindow(window) },
        (Some(icon), WM_DESTROY) => icon.remove(),
        (Some(icon), message) if message == icon.new_taskbar => icon.put(),
        // SAFETY: these are the arguments that came.
        _ => return unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
    0
}

impl Icon {
    /// Until somebody closes the window.
    fn run(&self, calls: &Calls) {
        let calls = calls.0.as_raw_handle();
        // SAFETY: the window belongs to this thread, and `self` stays where it
        // is until the window is gone.
        unsafe {
            SetWindowLongPtrW(self.window, GWLP_USERDATA, &raw const *self as isize);
            // Or Explorer could not tell an administrator's process.
            ChangeWindowMessageFilterEx(self.window, self.new_taskbar, MSGFLT_ALLOW, null_mut());
            self.put();
            let mut message = MSG::default();
            loop {
                if MsgWaitForMultipleObjects(1, &calls, 0, INFINITE, QS_ALLINPUT) == WAIT_OBJECT_0 {
                    self.order(Order::Show);
                }
                while PeekMessageW(&mut message, null_mut(), 0, 0, PM_REMOVE) != 0 {
                    if message.message == WM_QUIT {
                        return;
                    }
                    DispatchMessageW(&message);
                }
            }
        }
    }

    fn order(&self, order: Order) {
        // Nobody asks any more when the app is about to end.
        let _ = self.orders.send(order);
        self.ctx.request_repaint();
    }

    /// Put the icon on a new taskbar, or a sharper one on a taskbar that has
    /// changed its size.
    fn put(&self) {
        // SAFETY: nobody has this icon any more, now that there is another one.
        unsafe {
            let side = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForWindow(self.window));
            let old = self.picture.replace(picture(side));
            // The taskbar refuses to add what it has already.
            let there = self.send(NIM_ADD) || self.send(NIM_MODIFY);
            let there = there && self.send(NIM_SETVERSION);
            self.shared.there.store(there, Ordering::Relaxed);
            if !old.is_null() {
                DestroyIcon(old);
            }
            if !there {
                log::warn!("the taskbar has not taken the icon");
            }
        }
    }

    fn remove(&self) {
        self.shared.there.store(false, Ordering::Relaxed);
        self.send(NIM_DELETE);
        // SAFETY: the taskbar has just forgotten the icon.
        unsafe {
            DestroyIcon(self.picture.replace(null_mut()));
            PostQuitMessage(0);
        }
    }

    /// Returns whether the taskbar agrees.
    fn send(&self, message: NOTIFY_ICON_MESSAGE) -> bool {
        let icon = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.window,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP,
            uCallbackMessage: CLICK,
            hIcon: self.picture.get(),
            szTip: tip(self.shared.shown.lock().unwrap().track.as_deref()),
            Anonymous: NOTIFYICONDATAW_0 {
                uVersion: NOTIFYICON_VERSION_4,
            },
            ..Default::default()
        };
        // SAFETY: the taskbar only reads it, and is done when this returns.
        unsafe { Shell_NotifyIconW(message, &icon) != 0 }
    }

    fn open_menu(&self, x: i16, y: i16) {
        let entries = entries(&self.shared.shown.lock().unwrap());
        // SAFETY: the menu is gone at the end, and has its own copy of each text.
        let chosen = unsafe {
            let menu = CreatePopupMenu();
            for (id, (order, text, enabled)) in (1..).zip(&entries) {
                if matches!(order, Order::PlayOrPause | Order::Quit) {
                    AppendMenuW(menu, MF_SEPARATOR, 0, null());
                }
                let look = if *enabled { MF_STRING } else { MF_GRAYED };
                let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
                AppendMenuW(menu, look, id, text.as_ptr());
            }
            // What a click on the icon does as well.
            SetMenuDefaultItem(menu, 1, 0);
            // Otherwise the menu would stay when the listener clicks elsewhere.
            SetForegroundWindow(self.window);
            let side = match GetSystemMetrics(SM_MENUDROPALIGNMENT) {
                0 => TPM_LEFTALIGN,
                _ => TPM_RIGHTALIGN,
            };
            let how = side | TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY;
            let chosen = TrackPopupMenuEx(menu, how, x.into(), y.into(), self.window, null());
            DestroyMenu(menu);
            // Otherwise the next menu would close at once.
            PostMessageW(self.window, WM_NULL, 0, 0);
            chosen
        };
        let chosen = (chosen as usize).checked_sub(1);
        let order = chosen.and_then(|entry| Some(entries.get(entry)?.0));
        if order != Some(Order::Show) {
            // Whoever uses the keyboard goes on where they were.
            self.send(NIM_SETFOCUS);
        }
        if let Some(order) = order {
            self.order(order);
        }
    }
}

/// The menu from top to bottom, and which entries can be chosen.
fn entries(shown: &Shown) -> [(Order, &'static str, bool); 5] {
    let any = shown.track.is_some();
    let toggle = if shown.playing {
        say().pause
    } else {
        say().play
    };
    [
        (Order::Show, say().open_app, true),
        (Order::PlayOrPause, toggle, any && shown.ready),
        (Order::Next, say().next, any),
        (Order::Previous, say().previous, any),
        (Order::Quit, say().quit, true),
    ]
}

/// What the taskbar says about the icon, which is also its name for a screen
/// reader. Windows has room for 127 units and the zero after them.
fn tip(track: Option<&SavedTrack>) -> [u16; 128] {
    let text = match track {
        Some(track) => format_smolstr!("{NAME}\n{} · {}", track.title, track.artist),
        None => SmolStr::new_static(NAME),
    };
    let mut tip = [0; 128];
    let last = tip.len() - 1;
    for (place, unit) in tip[..last].iter_mut().zip(text.encode_utf16()) {
        *place = unit;
    }
    // The first half of a letter is nothing without the other one.
    if (0xd800..0xdc00).contains(&tip[last - 1]) {
        tip[last - 1] = 0;
    }
    tip
}

/// The icons of a window, for its frame and for the taskbar.
pub fn set_icons(window: HWND) {
    for (which, side) in [(ICON_BIG, SM_CXICON), (ICON_SMALL, SM_CXSMICON)] {
        // SAFETY: the window is there, and keeps the icon until the app ends.
        unsafe {
            let picture = picture(GetSystemMetrics(side));
            SendMessageW(window, WM_SETICON, which as usize, picture as isize);
        }
    }
}

/// The icon that the program file has from `build.rs`, in one of its sizes.
fn picture(side: i32) -> HICON {
    let number = without_provenance(1);
    // SAFETY: a number is as good as a name, and the program has its own.
    unsafe {
        let program = GetModuleHandleW(null());
        LoadImageW(program, number, IMAGE_ICON, side, side, LR_DEFAULTCOLOR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(tip: &[u16]) -> String {
        let end = tip.iter().position(|&unit| unit == 0).unwrap();
        String::from_utf16(&tip[..end]).unwrap()
    }

    #[test]
    fn the_icon_tells_what_is_playing() {
        assert_eq!(text(&tip(None)), NAME);
        let mut track = SavedTrack {
            title: "Amor a Três".into(),
            artist: "Bruno & Marrone".into(),
            ..Default::default()
        };
        let told = text(&tip(Some(&track)));
        assert_eq!(told, "Sonzeira\nAmor a Três · Bruno & Marrone");
        // The last letter that fits needs two units.
        for (letters, shown) in [(116, 118), (117, 117), (118, 118)] {
            track.title = format!("{}🎵🎵", "a".repeat(letters)).into();
            let told = text(&tip(Some(&track)));
            let title = told.strip_prefix("Sonzeira\n").unwrap();
            assert_eq!(title.encode_utf16().count(), shown, "{letters}");
        }
    }

    #[test]
    fn the_menu_offers_what_can_be_done() {
        let offered = |shown: &Shown| {
            let entries = entries(shown).into_iter();
            let offered = entries.filter(|(.., enabled)| *enabled);
            offered.map(|(order, ..)| order).collect::<Vec<_>>()
        };
        let mut shown = Shown::default();
        assert_eq!(offered(&shown), [Order::Show, Order::Quit]);
        shown.track = Some(Arc::default());
        let (first, last) = (Order::Show, Order::Quit);
        let skip = [Order::Next, Order::Previous];
        assert_eq!(offered(&shown), [first, skip[0], skip[1], last]);
        shown.ready = true;
        let all = [first, Order::PlayOrPause, skip[0], skip[1], last];
        assert_eq!(offered(&shown), all);
    }

    #[test]
    fn one_process_for_each_folder() {
        let base = std::env::temp_dir().join(format!("sonzeira-calls-{}", std::process::id()));
        let first = Calls::first(&base.join("one")).unwrap();
        // Another way to the same place.
        assert!(Calls::first(&base.join("two/../one")).is_none());
        let other = Calls::first(&base.join("two")).unwrap();
        let called = |calls: &Calls| {
            // SAFETY: the event is open.
            let wait = unsafe {
                windows_sys::Win32::System::Threading::WaitForSingleObject(
                    calls.0.as_raw_handle(),
                    0,
                )
            };
            wait == WAIT_OBJECT_0
        };
        assert!(called(&first) && !called(&first), "one call is one order");
        assert!(!called(&other));
        // The next version starts when this one has ended.
        drop(first);
        assert!(Calls::first(&base.join("one")).is_some());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn the_icon_has_the_size_of_the_taskbar() {
        let file = include_bytes!("../assets/icon.ico");
        let sizes = file[6..].as_chunks::<16>().0.iter().map(|entry| entry[0]);
        let sizes: Vec<u8> = sizes.take(file[4].into()).collect();
        // From 100 to 400 %. Windows does not make a picture smaller very well.
        for side in [16, 20, 24, 28, 32, 36, 40, 48, 56, 64] {
            assert!(sizes.contains(&side), "{side}");
            let picture = picture(side.into());
            assert!(!picture.is_null(), "{side}");
            // SAFETY: nobody else has it.
            unsafe { DestroyIcon(picture) };
        }
    }
}
