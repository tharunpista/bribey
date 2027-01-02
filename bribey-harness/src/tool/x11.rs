//! What `desktop` and `open` need from an X server: the list of windows, a picture of one, and keys and clicks that
//! can only land in the window they are meant for. In a Wayland session this reaches the programs that run through
//! Xwayland and no others.

use std::thread::sleep;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _};
use x11rb::protocol::xproto::*;
use x11rb::protocol::xtest::ConnectionExt as _;
use x11rb::rust_connection::RustConnection;

const FOCUS_TIME: Duration = Duration::from_secs(2);
const SHIFT: u32 = 0xffe1;
const CONTROL: u32 = 0xffe3;
const ALT: u32 = 0xffe9;

pub(super) struct X {
    c: RustConnection,
    root: u32,
    screen: usize,
}

#[derive(Debug, Clone)]
pub(super) struct XWindow {
    pub id: u32,
    pub pid: u32,
    /// WM_CLASS: the instance and class names.
    pub class: [String; 2],
    pub title: String,
}

/// One key with the keys held around it, as keysyms.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Stroke {
    pub held: Vec<u32>,
    pub key: u32,
}

fn lost<E>(_: E) -> String {
    "the window or the display did not answer; read the window again".into()
}

impl X {
    pub fn connect() -> Result<X, String> {
        let (c, screen) = x11rb::connect(None).map_err(|_| "no X display, so windows cannot be photographed, brought to the front or sent keys here")?;
        let root = c.setup().roots[screen].root;
        Ok(X { c, root, screen })
    }

    fn atom(&self, name: &str) -> Result<u32, String> {
        Ok(self.c.intern_atom(false, name.as_bytes()).map_err(lost)?.reply().map_err(lost)?.atom)
    }

    fn property(&self, window: u32, name: &str) -> Vec<u8> {
        let get = || Some(self.c.get_property(false, window, self.atom(name).ok()?, AtomEnum::ANY, 0, 4096).ok()?.reply().ok()?.value);
        get().unwrap_or_default()
    }

    pub fn text(&self, window: u32, name: &str) -> String {
        String::from_utf8_lossy(&self.property(window, name)).into_owned()
    }

    fn pid(&self, window: u32) -> Option<u32> {
        // From the server: a window's own _NET_WM_PID can be missing or wrong.
        let spec = ClientIdSpec { client: window, mask: ClientIdMask::LOCAL_CLIENT_PID };
        let ids = self.c.res_query_client_ids(&[spec]).ok()?.reply().ok()?.ids;
        ids.iter().find_map(|i| i.value.first().copied()).filter(|pid| *pid > 0)
    }

    /// The windows the window manager lists. One whose process is unknown could be our own terminal, so it is left out.
    pub fn windows(&self) -> Vec<XWindow> {
        let list = self.property(self.root, "_NET_CLIENT_LIST");
        let ids = list.as_chunks::<4>().0.iter().map(|b| u32::from_ne_bytes(*b));
        ids.filter_map(|id| {
            let class = self.text(id, "WM_CLASS");
            let mut class = class.split('\0').map(String::from);
            let title = Some(self.text(id, "_NET_WM_NAME")).filter(|t| !t.is_empty()).unwrap_or_else(|| self.text(id, "WM_NAME"));
            Some(XWindow { id, pid: self.pid(id)?, class: [class.next()?, class.next().unwrap_or_default()], title })
        })
        .collect()
    }

    pub fn raise(&self, window: u32) -> Result<(), String> {
        // Source 2: on behalf of the user, so the window manager does not hold it back.
        let message = ClientMessageEvent::new(32, window, self.atom("_NET_ACTIVE_WINDOW")?, [2, 0, 0, 0, 0]);
        self.c.send_event(false, self.root, EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT, message).map_err(lost)?;
        self.c.flush().map_err(lost)
    }

    /// The window's own pixels as RGBA, whatever lies over it, with its width and height.
    pub fn picture(&self, window: u32) -> Result<(Vec<u8>, u32, u32), String> {
        // Without a compositor the pixels of a window in front would be in the picture.
        let owner = self.c.get_selection_owner(self.atom(&format!("_NET_WM_CM_S{}", self.screen))?).map_err(lost)?.reply().map_err(lost)?.owner;
        if owner == x11rb::NONE {
            return Err("a picture of one window needs a compositing window manager, and none runs".into());
        }
        let size = self.c.get_geometry(window).map_err(lost)?.reply().map_err(lost)?;
        let image = self.c.get_image(ImageFormat::Z_PIXMAP, window, 0, 0, size.width, size.height, !0).map_err(lost)?.reply();
        let image = image.map_err(|_| "the window could not be photographed: it is minimised or partly off the screen; bring it to the front with open")?;
        if !matches!(image.depth, 24 | 32) || self.c.setup().image_byte_order != ImageOrder::LSB_FIRST {
            return Err("this display's colour format is not supported".into());
        }
        let rgba = image.data.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
        Ok((rgba, size.width.into(), size.height.into()))
    }

    /// Brings the window to the front and runs `send` only while it verifiably has the keyboard and, with `at`, lies on
    /// top at that place. The server is held from the check to the last event, so nothing can change in between.
    fn guarded(&self, window: u32, at: Option<(i16, i16)>, send: &dyn Fn() -> Result<(), String>) -> Result<(), String> {
        let until = Instant::now() + FOCUS_TIME;
        self.raise(window)?;
        loop {
            self.c.grab_server().map_err(lost)?;
            let done = match self.ready(window, at) {
                Ok(()) => Ok(send()),
                Err(why) => Err(why),
            };
            self.c.ungrab_server().map_err(lost)?;
            // A reply means that all of it was carried out.
            self.c.get_input_focus().map_err(lost)?.reply().map_err(lost)?;
            match done {
                Ok(sent) => return sent,
                Err(why) if Instant::now() > until => return Err(format!("nothing was sent: {why}")),
                Err(_) => sleep(Duration::from_millis(50)),
            }
        }
    }

    fn ready(&self, window: u32, at: Option<(i16, i16)>) -> Result<(), String> {
        let mut focus = self.c.get_input_focus().map_err(lost)?.reply().map_err(lost)?.focus;
        while focus != window {
            // 0 and 1 are "none" and "wherever the pointer is".
            if focus <= 1 || focus == self.root {
                return Err("the window did not get the keyboard focus: a system dialog or the desktop holds it. Ask the user to answer that, or to click on the window".into());
            }
            focus = self.c.query_tree(focus).map_err(lost)?.reply().map_err(lost)?.parent;
        }
        let pointer = self.c.query_pointer(self.root).map_err(lost)?.reply().map_err(lost)?;
        let held = KeyButMask::SHIFT | KeyButMask::LOCK | KeyButMask::CONTROL | KeyButMask::MOD1 | KeyButMask::MOD4 | KeyButMask::BUTTON1;
        if u16::from(pointer.mask) & u16::from(held) != 0 {
            return Err("the user is holding a key or mouse button, or Caps Lock is on".into());
        }
        // A menu or a system dialog can hold the keyboard while the window still has the focus.
        let grab = self.c.grab_keyboard(false, self.root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC).map_err(lost)?.reply().map_err(lost)?;
        if grab.status != GrabStatus::SUCCESS {
            return Err("an open menu or a system dialog holds the keyboard".into());
        }
        self.c.ungrab_keyboard(x11rb::CURRENT_TIME).map_err(lost)?;
        let Some((x, y)) = at else { return Ok(()) };
        let size = self.c.get_geometry(window).map_err(lost)?.reply().map_err(lost)?;
        if x < 0 || y < 0 || x as u16 >= size.width || y as u16 >= size.height {
            return Err("that position is outside the window".into());
        }
        let place = self.c.translate_coordinates(window, self.root, x, y).map_err(lost)?.reply().map_err(lost)?;
        let mut over = self.root;
        while over != window {
            over = self.c.translate_coordinates(self.root, over, place.dst_x, place.dst_y).map_err(lost)?.reply().map_err(lost)?.child;
            if over == x11rb::NONE {
                return Err("another window covers that position, or it is off the screen".into());
            }
        }
        Ok(())
    }

    fn fake(&self, kind: u8, detail: u8, x: i16, y: i16) -> Result<(), String> {
        self.c.xtest_fake_input(kind, detail, 0, self.root, x, y, 0).map(drop).map_err(lost)
    }

    /// A left click at a place in the window. The pointer goes back to where the user had it.
    pub fn click(&self, window: u32, x: i16, y: i16) -> Result<(), String> {
        self.guarded(window, Some((x, y)), &|| {
            let was = self.c.query_pointer(self.root).map_err(lost)?.reply().map_err(lost)?;
            let to = self.c.translate_coordinates(window, self.root, x, y).map_err(lost)?.reply().map_err(lost)?;
            self.fake(MOTION_NOTIFY_EVENT, 0, to.dst_x, to.dst_y)?;
            self.fake(BUTTON_PRESS_EVENT, 1, 0, 0)?;
            self.fake(BUTTON_RELEASE_EVENT, 1, 0, 0)?;
            self.fake(MOTION_NOTIFY_EVENT, 0, was.root_x, was.root_y)
        })
    }

    /// Presses keys in the window, a few at a time so that the focus is checked again on the way.
    // shortcut: the first keyboard layout only; read the active XKB group when a user switches layouts.
    pub fn press(&self, window: u32, strokes: &[Stroke]) -> Result<(), String> {
        let setup = self.c.setup();
        let (first, last) = (setup.min_keycode, setup.max_keycode);
        let map = self.c.get_keyboard_mapping(first, last - first + 1).map_err(lost)?.reply().map_err(lost)?;
        let rows = || map.keysyms.chunks(usize::from(map.keysyms_per_keycode).max(1));
        let code = |sym: u32, level: usize| rows().position(|row| row.get(level) == Some(&sym)).map(|i| first + i as u8);
        let mut keys = Vec::new();
        for stroke in strokes {
            let (mut held, key) = match (code(stroke.key, 0), code(stroke.key, 1)) {
                (Some(key), _) => (stroke.held.clone(), key),
                (None, Some(key)) => ([&stroke.held[..], &[SHIFT]].concat(), key),
                _ => return Err("nothing was sent: the text has a character that is not on this keyboard".to_string()),
            };
            held.dedup();
            let held: Option<Vec<u8>> = held.into_iter().map(|sym| code(sym, 0)).collect();
            keys.push((held.ok_or("nothing was sent: this keyboard has no such modifier key")?, key));
        }
        for (i, part) in keys.chunks(40).enumerate() {
            let sent = self.guarded(window, None, &|| {
                for (held, key) in part {
                    held.iter().chain([key]).try_for_each(|k| self.fake(KEY_PRESS_EVENT, *k, 0, 0))?;
                    [key].into_iter().chain(held.iter().rev()).try_for_each(|k| self.fake(KEY_RELEASE_EVENT, *k, 0, 0))?;
                }
                Ok(())
            });
            sent.map_err(|e| if i == 0 { e } else { format!("only the first {} characters were typed: {e}", i * 40) })?;
        }
        Ok(())
    }
}

/// The keys that type `text`.
pub(super) fn typing(text: &str) -> Vec<Stroke> {
    let sym = |c: char| match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        c if (c as u32) < 0x100 => c as u32,
        c => 0x0100_0000 + c as u32,
    };
    text.chars().filter(|c| *c != '\r').map(|c| Stroke { held: Vec::new(), key: sym(c) }).collect()
}

/// A key or combination such as `Ctrl+S`. Those that a desktop keeps for itself are refused: they would act outside
/// the window.
pub(super) fn stroke(name: &str) -> Result<Stroke, String> {
    const NAMED: [(&str, u32); 15] = [
        ("enter", 0xff0d), ("escape", 0xff1b), ("tab", 0xff09), ("space", 0x20), ("backspace", 0xff08), ("delete", 0xffff), ("home", 0xff50), ("end", 0xff57),
        ("pageup", 0xff55), ("pagedown", 0xff56), ("arrowleft", 0xff51), ("arrowup", 0xff52), ("arrowright", 0xff53), ("arrowdown", 0xff54), ("insert", 0xff63),
    ];
    let bad = || format!("unknown key {name:?}: use Enter, Escape, Tab, Space, Backspace, Delete, Home, End, PageUp, PageDown, an arrow key (ArrowLeft), F1 to F12, a letter or digit, alone or with Ctrl, Shift or Ctrl+Shift, or Alt with a letter");
    let lower = name.trim().to_lowercase();
    let mut parts: Vec<&str> = lower.split('+').map(str::trim).collect();
    let last = parts.pop().unwrap_or_default();
    let mut chars = last.chars();
    let letter = match (chars.next(), chars.next()) {
        (Some(c), None) if c.is_ascii_alphanumeric() => Some(c),
        _ => None,
    };
    let function = last.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()).filter(|n| (1..=12).contains(n));
    let key = letter.map(|c| c as u32).or(function.map(|n| 0xffbd + n)).or_else(|| NAMED.iter().find(|n| n.0 == last).map(|n| n.1)).ok_or_else(bad)?;
    let held = match parts.as_slice() {
        [] => vec![],
        ["ctrl"] => vec![CONTROL],
        ["shift"] => vec![SHIFT],
        ["ctrl", "shift"] | ["shift", "ctrl"] => vec![CONTROL, SHIFT],
        ["alt"] if letter.is_some() => vec![ALT],
        _ => return Err(bad()),
    };
    // Ctrl with Tab, Escape or a function key can belong to the desktop; with letters it is the program's.
    if held.contains(&CONTROL) && letter.is_none() && !matches!(last, "enter" | "home" | "end" | "pageup" | "pagedown" | "arrowleft" | "arrowright" | "backspace" | "delete") {
        return Err(bad());
    }
    Ok(Stroke { held, key })
}

#[test]
fn combinations_that_belong_to_the_desktop_are_refused() {
    assert_eq!(stroke("Ctrl+S").unwrap(), Stroke { held: vec![CONTROL], key: 's' as u32 });
    assert_eq!(stroke("ctrl+shift+s").unwrap().held, [CONTROL, SHIFT]);
    assert_eq!((stroke("Enter").unwrap().key, stroke("F12").unwrap().key, stroke("ArrowDown").unwrap().key), (0xff0d, 0xffc9, 0xff54));
    for bad in ["Alt+Tab", "Alt+F4", "Alt+F2", "Ctrl+Alt+T", "Super+L", "Super", "Ctrl+Escape", "Ctrl+Insert", "", "+", "F13", "ab"] {
        assert!(stroke(bad).is_err(), "{bad}");
    }
    assert_eq!(typing("a\n\u{20ac}").iter().map(|s| s.key).collect::<Vec<_>>(), [0x61, 0xff0d, 0x0100_20ac]);
}
