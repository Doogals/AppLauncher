//! Window control on Linux, by asking the window manager (the EWMH standard).
//! Works on any X11 desktop. On Wayland it only sees apps running through
//! XWayland, because Wayland doesn't let one app see or move another's windows.
//!
//! Every function fails quietly to "nothing there": no display, no window manager
//! and a window that closed a moment ago are all normal.

use std::collections::HashSet;
use x11rb::connection::Connection;
use x11rb::protocol::res::{self, ClientIdMask, ClientIdSpec};
use x11rb::protocol::xproto::*;
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect { pub x: i32, pub y: i32, pub w: i32, pub h: i32 }

#[derive(Debug, Clone, PartialEq)]
pub struct Win {
    pub id: u32,
    pub pid: u32,
    pub title: String,
    /// WM_CLASS, both halves, lowercase. How desktops tell apps apart.
    pub class: String,
    pub instance: String,
    /// None = shown on every workspace, or unknown.
    pub desktop: Option<u32>,
}

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        _NET_CLIENT_LIST, _NET_CLIENT_LIST_STACKING, _NET_WM_NAME, _NET_WM_PID, _NET_WM_DESKTOP,
        _NET_WM_WINDOW_TYPE, _NET_WM_WINDOW_TYPE_NORMAL, _NET_WM_WINDOW_TYPE_DIALOG,
        _NET_WM_STATE, _NET_WM_STATE_SKIP_TASKBAR, _NET_WM_STATE_HIDDEN,
        _NET_WM_STATE_MAXIMIZED_VERT, _NET_WM_STATE_MAXIMIZED_HORZ, _NET_WM_STATE_FULLSCREEN,
        _NET_FRAME_EXTENTS, _GTK_FRAME_EXTENTS, _NET_MOVERESIZE_WINDOW, _NET_CLOSE_WINDOW, _NET_RESTACK_WINDOW,
        _NET_NUMBER_OF_DESKTOPS, _NET_CURRENT_DESKTOP, _NET_DESKTOP_NAMES,
    }
}

struct X { conn: RustConnection, root: u32, a: Atoms }

impl X {
    fn open() -> Option<X> {
        let (conn, screen) = x11rb::connect(None).ok()?;
        let root = conn.setup().roots[screen].root;
        let a = Atoms::new(&conn).ok()?.reply().ok()?;
        Some(X { conn, root, a })
    }

    fn prop(&self, win: u32, prop: u32) -> Option<GetPropertyReply> {
        let r = self.conn.get_property(false, win, prop, AtomEnum::ANY, 0, 65536).ok()?.reply().ok()?;
        (r.type_ != 0).then_some(r)
    }
    fn numbers(&self, win: u32, prop: u32) -> Vec<u32> {
        self.prop(win, prop).and_then(|r| r.value32().map(|v| v.collect())).unwrap_or_default()
    }
    fn number(&self, win: u32, prop: u32) -> Option<u32> { self.numbers(win, prop).first().copied() }
    fn text(&self, win: u32, prop: u32) -> Option<String> {
        self.prop(win, prop).map(|r| String::from_utf8_lossy(&r.value).into_owned())
    }

    /// Asks the window manager to do something to a window.
    fn ask(&self, win: u32, kind: u32, data: [u32; 5]) {
        let event = ClientMessageEvent::new(32, win, kind, data);
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        // Waiting for the reply matters: closing the connection straight after
        // sending can lose the message.
        if let Ok(sent) = self.conn.send_event(false, self.root, mask, event) { let _ = sent.check(); }
    }

    /// The X server's own answer. _NET_WM_PID is what the app *says*, and inside a
    /// Flatpak that is a number from its own sandbox, belonging to someone else here.
    fn pid(&self, win: u32) -> u32 {
        let spec = ClientIdSpec { client: win, mask: ClientIdMask::LOCAL_CLIENT_PID };
        res::query_client_ids(&self.conn, &[spec]).ok().and_then(|c| c.reply().ok())
            .and_then(|r| r.ids.first().and_then(|i| i.value.first().copied()))
            .or_else(|| self.number(win, self.a._NET_WM_PID)).unwrap_or(0)
    }

    /// A window the user would call an open app: not a panel, desktop, menu,
    /// splash screen, or a dialog belonging to another window.
    fn is_app_window(&self, win: u32) -> bool {
        let transient = self.number(win, AtomEnum::WM_TRANSIENT_FOR.into()).map_or(false, |o| o != 0 && o != self.root);
        let types = self.numbers(win, self.a._NET_WM_WINDOW_TYPE);
        let normal = types.is_empty() || types.contains(&self.a._NET_WM_WINDOW_TYPE_NORMAL)
            || types.contains(&self.a._NET_WM_WINDOW_TYPE_DIALOG);
        !transient && normal && !self.numbers(win, self.a._NET_WM_STATE).contains(&self.a._NET_WM_STATE_SKIP_TASKBAR)
    }

    fn win(&self, id: u32) -> Win {
        let class = self.text(id, AtomEnum::WM_CLASS.into()).unwrap_or_default().to_lowercase();
        let mut parts = class.split('\0');
        let instance = parts.next().unwrap_or("").to_string();
        Win {
            id,
            pid: self.pid(id),
            title: self.text(id, self.a._NET_WM_NAME).or_else(|| self.text(id, AtomEnum::WM_NAME.into())).unwrap_or_default(),
            class: parts.next().unwrap_or("").to_string(),
            instance,
            desktop: self.number(id, self.a._NET_WM_DESKTOP).filter(|&d| d != u32::MAX),
        }
    }

    /// left, right, top, bottom
    fn edges(&self, win: u32, prop: u32) -> [i32; 4] {
        match self.numbers(win, prop)[..] { [l, r, t, b, ..] => [l as i32, r as i32, t as i32, b as i32], _ => [0; 4] }
    }

    /// What the user sees: with the title bar the desktop adds, and without the
    /// invisible shadow border that GTK apps draw as part of their window.
    fn rect(&self, win: u32) -> Option<Rect> {
        let g = self.conn.get_geometry(win).ok()?.reply().ok()?;
        let p = self.conn.translate_coordinates(win, self.root, 0, 0).ok()?.reply().ok()?;
        let f = self.edges(win, self.a._NET_FRAME_EXTENTS);
        let s = self.edges(win, self.a._GTK_FRAME_EXTENTS);
        Some(Rect {
            x: p.dst_x as i32 - f[0] + s[0],
            y: p.dst_y as i32 - f[2] + s[2],
            w: g.width as i32 + f[0] + f[1] - s[0] - s[1],
            h: g.height as i32 + f[2] + f[3] - s[2] - s[3],
        })
    }
}

pub fn app_windows() -> Vec<Win> {
    let Some(x) = X::open() else { return vec![] };
    x.numbers(x.root, x.a._NET_CLIENT_LIST).into_iter().filter(|&w| x.is_app_window(w)).map(|w| x.win(w)).collect()
}

/// Every managed window, of any kind.
pub fn open_ids() -> HashSet<u32> {
    X::open().map(|x| x.numbers(x.root, x.a._NET_CLIENT_LIST).into_iter().collect()).unwrap_or_default()
}

pub fn rect(win: u32) -> Option<Rect> { X::open()?.rect(win) }

/// Puts the visible edge of a window at `r`.
pub fn place(win: u32, r: Rect) {
    let Some(x) = X::open() else { return };
    // Maximized and full-screen windows ignore being moved.
    let state = x.numbers(win, x.a._NET_WM_STATE);
    if state.contains(&x.a._NET_WM_STATE_FULLSCREEN) {
        x.ask(win, x.a._NET_WM_STATE, [0, x.a._NET_WM_STATE_FULLSCREEN, 0, 2, 0]);
    }
    if state.contains(&x.a._NET_WM_STATE_MAXIMIZED_VERT) || state.contains(&x.a._NET_WM_STATE_MAXIMIZED_HORZ) {
        x.ask(win, x.a._NET_WM_STATE, [0, x.a._NET_WM_STATE_MAXIMIZED_VERT, x.a._NET_WM_STATE_MAXIMIZED_HORZ, 2, 0]);
    }
    let f = x.edges(win, x.a._NET_FRAME_EXTENTS);
    let s = x.edges(win, x.a._GTK_FRAME_EXTENTS);
    let (w, h) = (r.w - f[0] - f[1] + s[0] + s[1], r.h - f[2] - f[3] + s[2] + s[3]);
    // Gravity NorthWest: x and y are the outer corner, w and h the app's own area.
    // Bits 8-11 say all four are given; 2 in bits 12+ says a tool is asking.
    const FLAGS: u32 = 1 | 0xF << 8 | 2 << 12;
    x.ask(win, x.a._NET_MOVERESIZE_WINDOW, [FLAGS, (r.x - s[0]) as u32, (r.y - s[2]) as u32, w.max(1) as u32, h.max(1) as u32]);
}

pub fn close(win: u32) {
    if let Some(x) = X::open() { x.ask(win, x.a._NET_CLOSE_WINDOW, [0, 2, 0, 0, 0]); }
}

pub fn raise_or_lower(win: u32, raise: bool) {
    if let Some(x) = X::open() { x.ask(win, x.a._NET_RESTACK_WINDOW, [2, 0, if raise { 0 } else { 1 }, 0, 0]); }
}

/// Is any other window on this workspace on top of part of this one?
pub fn is_covered(win: u32) -> bool {
    let Some(x) = X::open() else { return false };
    let Some(me) = x.rect(win) else { return false };
    let here = x.number(x.root, x.a._NET_CURRENT_DESKTOP);
    let above = x.numbers(x.root, x.a._NET_CLIENT_LIST_STACKING).into_iter().skip_while(|&w| w != win).skip(1);
    for w in above {
        if !x.is_app_window(w) || x.numbers(w, x.a._NET_WM_STATE).contains(&x.a._NET_WM_STATE_HIDDEN) { continue; }
        if x.number(w, x.a._NET_WM_DESKTOP).map_or(false, |d| d != u32::MAX && Some(d) != here) { continue; }
        if let Some(r) = x.rect(w) {
            if r.x < me.x + me.w && me.x < r.x + r.w && r.y < me.y + me.h && me.y < r.y + r.h { return true; }
        }
    }
    false
}

// ── Workspaces ──────────────────────────────────────────────────────────────

/// The name of each workspace, in order.
pub fn desktops() -> Vec<String> {
    let Some(x) = X::open() else { return vec![] };
    let count = x.number(x.root, x.a._NET_NUMBER_OF_DESKTOPS).unwrap_or(0).min(64) as usize;
    let names = x.text(x.root, x.a._NET_DESKTOP_NAMES).unwrap_or_default();
    let mut names: Vec<String> = names.split('\0').take(count).map(String::from).collect();
    names.resize(count, String::new());
    names
}

pub fn current_desktop() -> Option<u32> {
    let x = X::open()?;
    x.number(x.root, x.a._NET_CURRENT_DESKTOP)
}

pub fn switch_desktop(index: u32) {
    if let Some(x) = X::open() { x.ask(x.root, x.a._NET_CURRENT_DESKTOP, [index, 0, 0, 0, 0]); }
}

pub fn set_desktop_count(count: u32) {
    if let Some(x) = X::open() { x.ask(x.root, x.a._NET_NUMBER_OF_DESKTOPS, [count, 0, 0, 0, 0]); }
}

pub fn window_desktop(win: u32) -> Option<u32> {
    let x = X::open()?;
    x.number(win, x.a._NET_WM_DESKTOP).filter(|&d| d != u32::MAX)
}

pub fn move_to_desktop(win: u32, index: u32) {
    if let Some(x) = X::open() { x.ask(win, x.a._NET_WM_DESKTOP, [index, 2, 0, 0, 0]); }
}

// ── Keyboard and mouse ──────────────────────────────────────────────────────

fn held(button: KeyButMask) -> bool {
    X::open().and_then(|x| x.conn.query_pointer(x.root).ok()?.reply().ok()).map_or(false, |p| p.mask.contains(button))
}
pub fn shift_held() -> bool { held(KeyButMask::SHIFT) }
pub fn left_button_held() -> bool { held(KeyButMask::BUTTON1) }
