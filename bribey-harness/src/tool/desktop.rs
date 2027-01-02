//! `desktop`: reads and operates the windows of other programs (Linux only).
//!
//! In order: the program's accessibility controls (AT-SPI), its own commands on D-Bus (GTK actions, media players),
//! and for a program with neither, a picture of its one window with clicks and keys at a place in it. Keys and clicks
//! are sent only while that window verifiably has the focus (see `x11`), never to the screen at large. Password
//! dialogs, administrator programs and terminals are never operated.

#![cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]

use serde_json::{json, Value};

use super::{object, Call, Def};
use crate::permission::sensitive_label;

pub(crate) const MAX_CONTROLS: usize = 100;
const MAX_LABEL: usize = 80;
const MAX_VALUE: usize = 200;

/// One thing in a window or web page that can be read or operated. Its number is its place in the list, from 1.
#[derive(Debug, Clone, Default, PartialEq, serde::Deserialize)]
pub(crate) struct Control {
    pub role: String,
    pub label: String,
    pub value: String,
    /// A password or similar: never read, never typed into.
    pub secret: bool,
    /// The label, before it was cut for display, names something that cannot be taken back.
    #[serde(default)]
    pub risky: bool,
}

impl Control {
    /// Labels and values come from other programs: one line each, so none can pass for another entry.
    pub fn tidy(mut self) -> Control {
        self.risky = sensitive_label(&self.label) || sensitive_label(&self.role);
        self.role = line(&self.role, MAX_LABEL);
        self.label = line(&self.label, MAX_LABEL);
        self.value = if self.secret { String::new() } else { line(&self.value, MAX_VALUE) };
        self
    }

    pub fn name(&self) -> String {
        format!("{} {:?}", self.role, self.label)
    }

    /// Whether a use of this control is confirmed in every mode. Enter can send a form whatever the field is called.
    pub fn confirm(&self, action: &str, key: &str) -> bool {
        // A document has no label; a field that could be a password was listed without its text.
        let unnamed = self.label.is_empty() && (action != "type" || self.value.starts_with('['));
        // `type` replaces the whole text, and the model saw only its start.
        let unseen = action == "type" && self.value.ends_with("...");
        unnamed || unseen || key == "Enter" || self.risky
    }

    /// Whether this is still the control that was listed and approved. Its value may differ.
    pub fn same(&self, listed: &Control) -> bool {
        (&self.role, &self.label, self.secret, self.risky) == (&listed.role, &listed.label, listed.secret, listed.risky)
    }
}

/// `text` on one line, at most `max` characters.
pub(crate) fn line(text: &str, max: usize) -> String {
    let flat = crate::tools::visible_text(text).split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(max) {
        Some((at, _)) => format!("{}...", &flat[..at]),
        None => flat,
    }
}

pub(crate) fn numbered(controls: &[Control]) -> String {
    let mut out = String::new();
    for (i, c) in controls.iter().enumerate() {
        out.push_str(&format!("{}. {}", i + 1, c.name()));
        if c.secret {
            out.push_str(" (password: hidden, the user must fill it in)");
        } else if !c.value.is_empty() {
            out.push_str(&format!(" = {:?}", c.value));
        }
        out.push('\n');
    }
    out
}

/// The control a call names. Errors say what to do next and carry no text from the window.
pub(crate) fn pick<'a>(controls: &'a [Control], args: &Value) -> Result<(usize, &'a Control), String> {
    let n = args["control"].as_u64().ok_or("missing number argument 'control'")? as usize;
    let found = n.checked_sub(1).and_then(|i| Some((i, controls.get(i)?)));
    let (i, control) = found.ok_or_else(|| format!("there is no control {n} in the last list ({} controls); read again", controls.len()))?;
    if control.secret {
        return Err("password fields are never read or typed into; ask the user to fill it in".into());
    }
    if control.role.starts_with("disabled ") {
        return Err(format!("control {n} is disabled; something else has to be done first"));
    }
    Ok((i, control))
}

/// What `type` puts in a field. A credential Bribey knows never leaves through it.
pub(crate) fn typed(args: &Value) -> Result<&str, String> {
    let text = args["text"].as_str().ok_or("missing string argument 'text'")?;
    no_secret(text)?;
    Ok(text)
}

pub(crate) fn no_secret(text: &str) -> Result<(), String> {
    match bribey_providers::secret_scan::scan(text, &bribey_providers::secret_scan::loaded_secrets()) {
        Some(_) => Err("refused: this contains a possible credential".into()),
        None => Ok(()),
    }
}

/// How an action on a control reads in a question and, without the typed text, in the audit log.
pub(crate) fn describe(action: &str, control: &Control, args: &Value) -> (String, String) {
    let target = match action {
        "key" => format!("press {} on {}", line(args["key"].as_str().unwrap_or_default(), 20), control.name()),
        _ => format!("{action} {}", control.name()),
    };
    let shown = match action {
        "type" => format!("{target}, replacing its whole text with {:?}", line(args["text"].as_str().unwrap_or_default(), 300)),
        _ => target.clone(),
    };
    (target, shown)
}

pub(super) const DEF: Def = Def {
    name: "desktop",
    description: || "See and operate the open windows of any program (start one with open). action: windows lists them; read lists one window's controls and app commands by number (window: words from its app or title; find: only those whose label has this text); click, type (replaces the field's text) and key act on control, a number from the last list. Without control, key sends a key or combination such as Ctrl+S to the window that was read. If a program shows no controls: screenshot gives a picture of its window, then click or type at x, y in that picture. Every action returns the window as it is now: check it before you go on. Password dialogs and terminals are off limits: ask the user.",
    schema: || {
        object(
            json!({
                "action": {"type": "string", "enum": ["windows", "read", "click", "type", "key", "screenshot"]},
                "window": {"type": "string", "description": "For read, screenshot: words from the app's name or the title"},
                "find": {"type": "string", "description": "For read: words of a control's label"},
                "control": {"type": "integer", "description": "For click, type, key: number from the last list"},
                "x": {"type": "integer", "description": "For click, type without control: pixels from the left of the last screenshot"},
                "y": {"type": "integer", "description": "Pixels from its top"},
                "text": {"type": "string", "description": "For type"},
                "key": {"type": "string", "description": "Enter, Escape, Tab, arrow keys (ArrowDown), a letter, or Ctrl, Shift or Alt with one: Ctrl+S"},
            }),
            &["action"],
        )
    },
    read_only: false,
    run,
};

#[cfg(not(target_os = "linux"))]
fn run(_: &mut Call, _: &Value) -> Result<String, String> {
    Err("desktop control is not supported yet on this system (only Linux)".into())
}

#[cfg(target_os = "linux")]
use linux::run;
#[cfg(target_os = "linux")]
pub(super) use linux::parent_of;

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use zbus::blocking::{connection::Builder, Connection};
    use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

    use super::super::x11::{self, XWindow, X};
    use super::*;
    use crate::permission::{password_label, Action, Asker, Risk};

    const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
    const ACTION: &str = "org.a11y.atspi.Action";
    const TEXT: &str = "org.a11y.atspi.Text";
    const COMPONENT: &str = "org.a11y.atspi.Component";
    const EDITABLE: &str = "org.a11y.atspi.EditableText";
    // Numbers from AtspiRole and AtspiStateType.
    /// Filler, icon, image, page tab list, panel, separator, paragraph, section: nothing to operate when they have no name.
    const LAYOUT: [u32; 8] = [20, 26, 27, 38, 39, 50, 73, 85];
    const RELATION_LABELLED_BY: u32 = 2;
    const ROLE_PASSWORD: u32 = 40;
    const ROLE_TERMINAL: u32 = 60;
    const STATE_EDITABLE: u32 = 7;
    const STATE_FOCUSED: u32 = 12;
    const STATE_MULTI_LINE: u32 = 17;
    const STATE_SENSITIVE: u32 = 24;
    const STATE_SHOWING: u32 = 25;
    const STATE_READ_ONLY: u32 = 43;

    const CALL_TIMEOUT: Duration = Duration::from_secs(2);
    const READ_TIME: Duration = Duration::from_secs(8);
    const MAX_NODES: usize = 3000;
    const MAX_WINDOWS: usize = 50;
    /// Pictures are made smaller than this, since a provider that resizes them would shift x and y.
    const MAX_SIDE: u32 = 1568;
    const MPRIS: &str = "/org/mpris/MediaPlayer2";
    /// Time for an app to show the result of an action.
    const SETTLE: Duration = Duration::from_millis(400);

    #[derive(Debug, Clone, PartialEq)]
    struct Node {
        bus: String,
        path: OwnedObjectPath,
    }

    /// What a numbered entry stands for.
    #[derive(Debug, Clone)]
    enum Part {
        Control(Node),
        /// An action the program publishes itself (org.gtk.Actions): bus name, object path, action.
        Command(String, String, String),
        /// A method of a media player (MPRIS): bus name, method.
        Player(String, &'static str),
    }

    #[derive(Debug, Clone)]
    struct Window {
        pid: u32,
        app: String,
        title: String,
        /// None for a program that is not on the accessibility bus.
        node: Option<Node>,
        /// Its X window; None under Wayland, or when it cannot be told apart.
        x: Option<u32>,
    }

    impl Window {
        fn name(&self) -> String {
            format!("{}: {:?}", self.app, self.title)
        }

        fn is(&self, other: &Window) -> bool {
            self.pid == other.pid && if self.node.is_some() || other.node.is_some() { self.node == other.node } else { self.x == other.x }
        }
    }

    /// The last window read: the numbers and the picture a later call uses. Static, since `ChatTools` lasts one turn.
    #[derive(Clone)]
    struct Last {
        window: Window,
        parts: Vec<Part>,
        controls: Vec<Control>,
        /// Window pixels for one pixel of the picture, and the picture's size; None when there is no picture.
        picture: Option<(usize, u32, u32)>,
    }

    static LAST: Mutex<Option<Last>> = Mutex::new(None);

    /// The accessibility bus and, for a program's own commands, the session bus.
    struct Bus {
        a11y: Connection,
        session: Connection,
        x: Result<X, String>,
    }

    impl Bus {
        fn connect() -> Result<Bus, String> {
            let fail = |e: zbus::Error| format!("the desktop's accessibility service is not available: {e}");
            let session = Builder::session().and_then(|b| b.method_timeout(CALL_TIMEOUT).build()).map_err(fail)?;
            let reply = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()).map_err(fail)?;
            let address: String = reply.body().deserialize().map_err(fail)?;
            Builder::address(address.as_str()).and_then(|b| b.method_timeout(CALL_TIMEOUT).build()).map(|a11y| Bus { a11y, session, x: X::connect() }).map_err(fail)
        }

        fn get<T, B>(&self, node: &Node, interface: &str, method: &str, body: &B) -> Result<T, String>
        where
            T: serde::de::DeserializeOwned + Type,
            B: serde::Serialize + DynamicType,
        {
            let fail = |_| "the window did not answer; read it again".to_string();
            let reply = self.a11y.call_method(Some(node.bus.as_str()), &node.path, Some(interface), method, body).map_err(fail)?;
            reply.body().deserialize().map_err(fail)
        }

        fn property(&self, node: &Node, interface: &str, name: &str) -> String {
            let value = self.get::<OwnedValue, _>(node, "org.freedesktop.DBus.Properties", "Get", &(interface, name));
            value.ok().and_then(|v| String::try_from(v).ok()).unwrap_or_default()
        }

        fn children(&self, node: &Node) -> Vec<Node> {
            let found: Vec<(String, OwnedObjectPath)> = self.get(node, ACCESSIBLE, "GetChildren", &()).unwrap_or_default();
            found.into_iter().map(|(bus, path)| Node { bus, path }).collect()
        }

        fn states(&self, node: &Node) -> u64 {
            let words: Vec<u32> = self.get(node, ACCESSIBLE, "GetState", &()).unwrap_or_default();
            words.iter().take(2).enumerate().fold(0, |all, (i, w)| all | u64::from(*w) << (32 * i))
        }

        fn pid(&self, on: &Connection, name: &str) -> Option<u32> {
            on.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "GetConnectionUnixProcessID", &name).ok()?.body().deserialize().ok()
        }

        /// Every open window that may be operated, and whether some were left out. First those on the accessibility
        /// bus, then the others the window manager knows.
        fn windows(&self) -> Result<(Vec<Window>, bool), String> {
            let root = Node { bus: "org.a11y.atspi.Registry".into(), path: OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").map_err(|e| e.to_string())? };
            let mut open: Vec<XWindow> = self.x.as_ref().map(X::windows).unwrap_or_default();
            let (mut out, mut hidden) = (Vec::new(), false);
            for app in self.children(&root) {
                // An app whose process is unknown could be our own terminal.
                let Some(pid) = self.pid(&self.a11y, &app.bus) else { continue };
                let name = line(&self.property(&app, ACCESSIBLE, "Name"), MAX_LABEL);
                // The window manager's title bars: a second entry per window, Bribey's terminal included.
                if name == "mutter-x11-frames" {
                    continue;
                }
                let windows: Vec<Node> = self.children(&app).into_iter().filter(|w| on(self.states(w), STATE_SHOWING)).collect();
                if off_limits(pid) {
                    hidden |= !windows.is_empty() && name != "gnome-shell";
                    continue;
                }
                for node in windows {
                    let title = self.property(&node, ACCESSIBLE, "Name");
                    let mine: Vec<&XWindow> = open.iter().filter(|x| x.pid == pid).collect();
                    let titled: Vec<&&XWindow> = mine.iter().filter(|x| x.title == title).collect();
                    let x = match (mine.as_slice(), titled.as_slice()) {
                        (_, [x]) => Some(x.id),
                        ([x], _) => Some(x.id),
                        _ => None,
                    };
                    out.push(Window { pid, app: name.clone(), title: line(&title, MAX_LABEL), node: Some(node), x });
                }
            }
            open.retain(|x| !out.iter().any(|w| w.pid == x.pid));
            for x in open {
                if off_limits(x.pid) || password_dialog(&x.title) {
                    hidden = true;
                } else {
                    out.push(Window { pid: x.pid, app: line(&x.class[1], MAX_LABEL), title: line(&x.title, MAX_LABEL), node: None, x: Some(x.id) });
                }
            }
            out.truncate(MAX_WINDOWS);
            Ok((out, hidden))
        }

        /// The commands a program offers on the session bus: its GTK actions without a parameter, and media keys.
        fn commands(&self, window: &Window) -> Vec<(Part, Control)> {
            let named = |label: &str, value: &str| {
                let control = Control { role: "app command".into(), label: label.into(), value: value.into(), ..Control::default() }.tidy();
                // A command's name is the developer's, not a caption: what it does is not known. Media keys are.
                Control { risky: !label.starts_with("media "), ..control }
            };
            let mut out = Vec::new();
            if let (Ok(x), Some(id)) = (&self.x, window.x) {
                let bus = x.text(id, "_GTK_UNIQUE_BUS_NAME");
                // The window says which bus name it has, so it is checked.
                if !bus.is_empty() && self.pid(&self.session, &bus) == Some(window.pid) {
                    for path in ["_GTK_WINDOW_OBJECT_PATH", "_GTK_APPLICATION_OBJECT_PATH"].map(|p| x.text(id, p)) {
                        type Described = HashMap<String, (bool, zbus::zvariant::Signature, Vec<OwnedValue>)>;
                        let all = (!path.is_empty()).then(|| self.session.call_method(Some(bus.as_str()), path.as_str(), Some("org.gtk.Actions"), "DescribeAll", &()).ok()).flatten();
                        let all: Described = all.and_then(|r| r.body().deserialize().ok()).unwrap_or_default();
                        let mut names: Vec<String> = all.into_iter().filter(|(_, (enabled, takes, _))| *enabled && takes.to_string().is_empty()).map(|a| a.0).collect();
                        names.sort();
                        out.extend(names.into_iter().map(|n| (Part::Command(bus.clone(), path.clone(), n.clone()), named(&n, ""))));
                    }
                }
            }
            let names = self.session.call_method(Some("org.freedesktop.DBus"), "/org/freedesktop/DBus", Some("org.freedesktop.DBus"), "ListNames", &()).ok();
            let names: Vec<String> = names.and_then(|r| r.body().deserialize().ok()).unwrap_or_default();
            for bus in names.into_iter().filter(|n| n.starts_with("org.mpris.MediaPlayer2.")) {
                if self.pid(&self.session, &bus) == Some(window.pid) {
                    let state = self.session.call_method(Some(bus.as_str()), MPRIS, Some("org.freedesktop.DBus.Properties"), "Get", &("org.mpris.MediaPlayer2.Player", "PlaybackStatus"));
                    let state: Option<OwnedValue> = state.ok().and_then(|r| r.body().deserialize().ok());
                    let state = state.and_then(|v| String::try_from(v).ok()).unwrap_or_default();
                    out.extend(["PlayPause", "Next", "Previous", "Stop"].map(|m| (Part::Player(bus.clone(), m), named(&format!("media {m}"), if m == "PlayPause" { &state } else { "" }))));
                }
            }
            out
        }

        /// The control at a node, or None for layout and plain containers.
        fn control(&self, node: &Node, role: u32, states: u64) -> Option<Control> {
            let has: Vec<String> = self.get(node, ACCESSIBLE, "GetInterfaces", &()).unwrap_or_default();
            let has = |name: &str| has.iter().any(|i| i == name);
            let name = self.property(node, ACCESSIBLE, "Name");
            let about = self.property(node, ACCESSIBLE, "Description");
            let editable = on(states, STATE_EDITABLE) || (has(EDITABLE) && !on(states, STATE_READ_ONLY));
            let hint = if editable { self.get::<HashMap<String, String>, _>(node, ACCESSIBLE, "GetAttributes", &()).ok().and_then(|mut a| a.remove("placeholder-text")) } else { None };
            let about = if about.trim().is_empty() { hint.unwrap_or_default() } else { about };
            let about = if editable && name.trim().is_empty() && about.trim().is_empty() { self.labelled_by(node) } else { about };
            let secret = role == ROLE_PASSWORD || (editable && (password_label(&name) || password_label(&about)));
            let value = if has(TEXT) && !secret { self.get(node, TEXT, "GetText", &(0i32, MAX_VALUE as i32 + 1)).unwrap_or_default() } else { String::new() };
            // Stands for a child inside the text; the child is listed itself.
            let value = value.replace('\u{fffc}', "");
            let actions = if has(ACTION) { self.actions(node) } else { Vec::new() };
            // GTK 4 reports a masked entry as plain text, so a one-line field that says nothing of itself is not shown.
            let blank = name.trim().is_empty() && about.trim().is_empty();
            let value = if editable && blank && !on(states, STATE_MULTI_LINE) && !value.is_empty() {
                format!("[{} characters, not shown: the field has no label and could be a password]", value.chars().count())
            } else {
                value
            };
            // Many toolkits repeat a label's text as its name.
            let value = if value == name { String::new() } else { value };
            let acts = !actions.is_empty() && !(blank && LAYOUT.contains(&role));
            // GTK 4 gives menu entries no name; the shortcut is then the only hint.
            let shortcut = actions.iter().map(|a| a.2.trim()).find(|s| acts && !s.trim_matches(';').is_empty() && !s.contains("VoidSymbol"));
            let value = match shortcut {
                Some(keys) if blank && value.is_empty() => format!("shortcut {keys}"),
                _ => value,
            };
            let empty = blank && value.trim().is_empty() && !editable && !secret;
            if empty && (!acts || LAYOUT.contains(&role)) {
                return None;
            }
            let label = match (name.trim(), about.trim()) {
                ("", about) => about.to_string(),
                (name, about) if about.is_empty() || about.eq_ignore_ascii_case(name) => name.to_string(),
                (name, about) => format!("{name} ({about})"),
            };
            let role = self.get::<String, _>(node, ACCESSIBLE, "GetRoleName", &()).unwrap_or_default();
            let state = match () {
                _ if on(states, STATE_READ_ONLY) => "read-only ",
                _ if !on(states, STATE_SENSITIVE) && (acts || editable) => "disabled ",
                _ => "",
            };
            let role = format!("{state}{role}");
            Some(Control { role, label, value, secret, risky: false }.tidy())
        }

        /// The text of the label next to a field that has no name of its own.
        fn labelled_by(&self, node: &Node) -> String {
            let all: Vec<(u32, Vec<(String, OwnedObjectPath)>)> = self.get(node, ACCESSIBLE, "GetRelationSet", &()).unwrap_or_default();
            let label = all.into_iter().filter(|r| r.0 == RELATION_LABELLED_BY).flat_map(|r| r.1).next();
            label.map(|(bus, path)| self.property(&Node { bus, path }, ACCESSIBLE, "Name")).unwrap_or_default()
        }

        /// A control's own actions as (name, description, shortcut), in the order `DoAction` counts them.
        fn actions(&self, node: &Node) -> Vec<(String, String, String)> {
            self.get(node, ACTION, "GetActions", &()).unwrap_or_default()
        }

        /// The controls of a window on the accessibility bus, whether some were left out, and whether one is a password.
        fn read(&self, root: &Node, find: &str, cancel: &AtomicBool) -> Result<(Vec<Node>, Vec<Control>, bool, bool), String> {
            let until = Instant::now() + READ_TIME;
            let find = find.to_lowercase();
            let (mut nodes, mut controls, mut seen, mut password) = (Vec::new(), Vec::<Control>::new(), 0, false);
            // A label that asks for a password, and a one-line field that does not say what it is for.
            let (mut asks, mut unnamed) = (false, Vec::new());
            let mut before = String::new();
            let mut stack = vec![root.clone()];
            let mut cut = false;
            while let Some(node) = stack.pop() {
                if cancel.load(Ordering::SeqCst) {
                    return Err("cancelled".into());
                }
                seen += 1;
                if seen > MAX_NODES || Instant::now() > until || controls.len() >= MAX_CONTROLS {
                    cut = true;
                    break;
                }
                let states = self.states(&node);
                if !on(states, STATE_SHOWING) {
                    continue;
                }
                let role: u32 = self.get(&node, ACCESSIBLE, "GetRole", &())?;
                // Typing in a terminal would run commands outside the sandbox and the shell's own questions. This also
                // covers Bribey's own window when tmux hides who started it.
                if role == ROLE_TERMINAL {
                    return Err("terminal windows are off limits; use shell for commands".into());
                }
                let control = if node == *root { None } else { self.control(&node, role, states) };
                let secret = control.as_ref().is_some_and(|c| c.secret);
                if let Some(c) = control {
                    // Captions, and in web pages the boxes and pieces of text inside what was just listed.
                    let caption = matches!(c.role.as_str(), "label" | "static" | "section");
                    asks |= caption && password_label(&c.label);
                    password |= secret;
                    if c.label.is_empty() && on(states, STATE_EDITABLE) && !on(states, STATE_MULTI_LINE) {
                        unnamed.push(controls.len());
                    }
                    let text = if c.label.is_empty() { &c.value } else { &c.label };
                    let repeated = caption && (*text == before || before.starts_with(&format!("{text} (")) || text.strip_suffix("...").is_some_and(|start| before.starts_with(start)));
                    if !caption || !repeated {
                        before.clone_from(text);
                    }
                    if !repeated && c.label.to_lowercase().contains(&find) {
                        nodes.push(node.clone());
                        controls.push(c);
                    }
                }
                if !secret {
                    stack.extend(self.children(&node).into_iter().rev());
                }
            }
            if asks && !unnamed.is_empty() {
                password = true;
                // With `find` some of them may not be in the list.
                for i in unnamed {
                    if let Some(control) = controls.get_mut(i).filter(|c| c.label.is_empty()) {
                        (control.secret, control.value) = (true, String::new());
                    }
                }
            }
            Ok((nodes, controls, cut, password))
        }

        /// Reads the window, keeps its numbers for the next call and shows them.
        fn show(&self, window: Window, find: &str, cancel: &AtomicBool) -> Result<String, String> {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            *last = None;
            let (nodes, mut controls, cut, _) = match &window.node {
                Some(node) => self.read(node, find, cancel)?,
                None => Default::default(),
            };
            let mut out = format!("window {}\n{}", window.name(), numbered(&controls));
            if cut {
                out.push_str("[more controls not shown: read again with find]\n");
            }
            let mut parts: Vec<Part> = nodes.into_iter().map(Part::Control).collect();
            let commands: Vec<_> = self.commands(&window).into_iter().filter(|(_, c)| c.label.to_lowercase().contains(&find.to_lowercase())).collect();
            if controls.is_empty() && find.is_empty() {
                let own = if commands.is_empty() { "it has no commands of its own on D-Bus" } else { "only the commands below" };
                out.push_str(&format!("no controls: this program does not support accessibility, or was started without it; {own}. Next: action screenshot, then click or type at x, y; or key\n"));
            }
            if !commands.is_empty() {
                let names: Vec<String> = commands.iter().enumerate().map(|(i, (_, c))| {
                    let state = if c.value.is_empty() { String::new() } else { format!(" ({})", c.value) };
                    format!("{}. {}{state}", controls.len() + i + 1, c.label)
                }).collect();
                out.push_str(&format!("app commands, for click: {}\n", names.join(", ")));
            }
            for (part, control) in commands {
                parts.push(part);
                controls.push(control);
            }
            *last = Some(Last { window, parts, controls, picture: None });
            Ok(out)
        }

        /// A picture of the window for the model, kept as the one that x and y refer to.
        fn photograph(&self, window: Window) -> Result<String, String> {
            let (x, id) = self.reach(&window)?;
            let (rgba, w, h) = x.picture(id)?;
            let (png, factor) = bribey_providers::image::shrink(&rgba, w, h, 1, MAX_SIDE);
            let shown = bribey_providers::image::read("the window.png", &png, true)?;
            let size = |n: u32| n.div_ceil(factor as u32);
            let out = format!("window {}; click and type take x, y in this picture:\n{shown}", window.name());
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            // The numbers of the last list still hold when it was of this window.
            let (parts, controls) = last.take().filter(|l| l.window.is(&window)).map(|l| (l.parts, l.controls)).unwrap_or_default();
            *last = Some(Last { window, parts, controls, picture: Some((factor, size(w), size(h))) });
            Ok(out)
        }

        fn reach(&self, window: &Window) -> Result<(&X, u32), String> {
            let x = self.x.as_ref().map_err(Clone::clone)?;
            Ok((x, window.x.ok_or("this window cannot be told apart from others of its program, or runs under Wayland: no picture, keys or positions there; use its controls")?))
        }

        /// Pictures, keys and positions bypass the controls, so the window is judged as a whole first: no password in
        /// it, and no terminal, where keys would run commands outside the sandbox.
        fn guard(&self, window: &Window, cancel: &AtomicBool) -> Result<(), String> {
            if terminal(window.pid) {
                return Err("terminal windows are off limits; use shell for commands".into());
            }
            let secret = match &window.node {
                // Nothing matches this, so the whole window is looked at.
                Some(node) => self.read(node, "\0", cancel)?.3,
                None => false,
            };
            if secret || password_dialog(&window.title) {
                return Err("this window asks for a password: it is not photographed and gets no keys or clicks; ask the user to fill it in".into());
            }
            Ok(())
        }

        /// What changed: the window after an action, and the program's other windows.
        fn after(&self, window: &Window, vision: bool, cancel: &AtomicBool) -> Result<String, String> {
            std::thread::sleep(SETTLE);
            let (open, hidden) = self.windows()?;
            let mut out = match open.iter().find(|w| w.is(window)) {
                Some(now) if now.node.is_none() && vision && self.guard(now, cancel).is_ok() => self.photograph(now.clone())? + "\n",
                Some(now) => self.show(now.clone(), "", cancel)?,
                None => "the window closed\n".into(),
            };
            let others: Vec<Window> = open.into_iter().filter(|w| w.pid == window.pid && !w.is(window)).collect();
            if !others.is_empty() {
                out.push_str(&format!("other windows of this app:\n{}", list(&others)));
            }
            if hidden {
                out.push_str(HIDDEN);
            }
            Ok(out)
        }

        /// For a field that only takes keys, as in Chromium: gives it the focus, checks that it has it, and types over
        /// its text.
        fn type_keys(&self, window: &Window, node: &Node, text: &str) -> Result<(), String> {
            let (x, id) = self.reach(window).map_err(|why| format!("this control does not take text, and keys cannot be sent: {why}"))?;
            if terminal(window.pid) {
                return Err("terminal windows are off limits; use shell for commands".into());
            }
            // On a button the same keys would press it.
            if !on(self.states(node), STATE_EDITABLE) {
                return Err("this control does not take text".into());
            }
            if text.contains('\t') {
                return Err("this field takes text as keys, and a tab would leave it. Leave tabs out".into());
            }
            if text.contains('\n') && !on(self.states(node), STATE_MULTI_LINE) {
                return Err("this field takes one line: a line break would press Enter. Leave it out".into());
            }
            x.raise(id)?;
            let until = Instant::now() + CALL_TIMEOUT;
            while !on(self.states(node), STATE_FOCUSED) {
                if Instant::now() > until {
                    return Err("this field did not take the focus, so nothing was typed. Next: screenshot, then type at x, y".into());
                }
                let _: Result<bool, String> = self.get(node, COMPONENT, "GrabFocus", &());
                std::thread::sleep(Duration::from_millis(100));
            }
            let mut keys = vec![x11::stroke("Ctrl+A")?];
            keys.extend(if text.is_empty() { vec![x11::stroke("Backspace")?] } else { x11::typing(text) });
            x.press(id, &keys)
        }

        fn use_part(&self, window: &Window, action: &str, part: &Part, listed: &Control, args: &Value) -> Result<(), String> {
            let fail = |_| "the program did not accept the command; read the window again".to_string();
            match part {
                Part::Control(node) => {
                    // Looked up after the answer: the window can change while the question is open.
                    let role: u32 = self.get(node, ACCESSIBLE, "GetRole", &())?;
                    let states = self.states(node);
                    let now = self.control(node, role, states).filter(|_| on(states, STATE_SHOWING));
                    if now.is_none_or(|now| !now.same(listed)) {
                        return Err("that control changed since it was read; read the window again".into());
                    }
                    self.act(action, window, node, args)
                }
                _ if action != "click" => Err("an app command can only be clicked".into()),
                Part::Command(bus, path, name) => {
                    let none: (Vec<OwnedValue>, HashMap<String, OwnedValue>) = Default::default();
                    self.session.call_method(Some(bus.as_str()), path.as_str(), Some("org.gtk.Actions"), "Activate", &(name, none.0, none.1)).map(drop).map_err(fail)
                }
                Part::Player(bus, method) => self.session.call_method(Some(bus.as_str()), MPRIS, Some("org.mpris.MediaPlayer2.Player"), *method, &()).map(drop).map_err(fail),
            }
        }

        fn act(&self, action: &str, window: &Window, node: &Node, args: &Value) -> Result<(), String> {
            if action == "type" {
                let text = typed(args)?;
                if self.get(node, EDITABLE, "SetTextContents", &text).unwrap_or(false) {
                    return Ok(());
                }
                return self.type_keys(window, node, text);
            }
            let names: Vec<String> = self.actions(node).into_iter().map(|a| a.0).collect();
            let index = choose(&names).ok_or("this control has no click of its own; use key on the window, or screenshot and click at x, y")?;
            let done: bool = self.get(node, ACTION, "DoAction", &(index as i32))?;
            if done { Ok(()) } else { Err("the app did not accept the click".into()) }
        }
    }

    fn on(states: u64, bit: u32) -> bool {
        states >> bit & 1 == 1
    }

    /// The action that a click means; the first one when none is named like it.
    fn choose(names: &[String]) -> Option<usize> {
        ["click", "press", "activate", "toggle", "jump"]
            .iter()
            .find_map(|want| names.iter().position(|n| n.to_lowercase().contains(want)))
            .or((!names.is_empty()).then_some(0))
    }

    fn stat(pid: u32) -> Option<String> {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()
    }

    pub(in super::super) fn parent_of(pid: u32) -> Option<u32> {
        parent(&stat(pid)?)
    }

    /// This process and everything that started it, the terminal included.
    fn ancestors() -> Vec<u32> {
        let mut out = vec![std::process::id()];
        while let Some(parent) = out.last().and_then(|pid| parent_of(*pid)) {
            if parent <= 1 || out.contains(&parent) {
                break;
            }
            out.push(parent);
        }
        out
    }

    /// Programs that are never listed or operated: our own terminal, the desktop's shell, those that ask for a
    /// password or run with other rights than the user's.
    fn off_limits(pid: u32) -> bool {
        const ASKERS: [&str; 11] = ["gnome-shell", "polkit", "policykit", "pinentry", "gcr-prompter", "askpass", "sudo", "gksu", "kdesu", "kwalletd", "keyring"];
        let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm")) else { return true };
        // SAFETY: getuid always succeeds.
        let user = unsafe { libc::getuid() };
        // "Uid:" and the real, effective, saved and file system user.
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let ours = status.lines().find_map(|l| l.strip_prefix("Uid:")).is_some_and(|ids| ids.split_whitespace().all(|id| id.parse() == Ok(user)));
        !ours || ASKERS.iter().any(|a| name.contains(a)) || ancestors().contains(&pid)
    }

    fn password_dialog(title: &str) -> bool {
        password_label(title) || title.to_lowercase().contains("authenticat")
    }

    /// Whether a program runs others on a terminal of its own, as every terminal window does.
    fn terminal(pid: u32) -> bool {
        // Field 7 of `stat`: the controlling terminal.
        let tty = |stat: &str| stat.rsplit_once(')').and_then(|s| s.1.split_whitespace().nth(4)?.parse::<i32>().ok()).unwrap_or(0);
        let own = stat(pid).map_or(0, |s| tty(&s));
        let all: HashMap<u32, (u32, i32)> = std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(|e| {
            let pid = e.file_name().to_str()?.parse().ok()?;
            let stat = stat(pid)?;
            Some((pid, (parent(&stat)?, tty(&stat))))
        }).collect();
        all.iter().filter(|(_, (_, tty))| *tty != 0 && *tty != own).any(|(child, _)| {
            let mut at = *child;
            // A process that ends and is replaced while this is read could make a circle.
            (0..64).any(|_| {
                at = all.get(&at).map_or(0, |p| p.0);
                at == pid
            })
        })
    }

    /// The parent in a `/proc/PID/stat` line; the program name before it is in brackets and can hold anything.
    fn parent(stat: &str) -> Option<u32> {
        stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
    }

    /// The windows with the whole text in their name, or else those with every word of it.
    fn matching(mut windows: Vec<Window>, wanted: &str) -> Vec<Window> {
        let wanted = wanted.trim().to_lowercase();
        let name = |w: &Window| format!("{} {}", w.app, w.title).to_lowercase();
        if windows.iter().any(|w| name(w).contains(&wanted)) {
            windows.retain(|w| name(w).contains(&wanted));
        } else {
            windows.retain(|w| wanted.split_whitespace().all(|word| name(w).contains(word)));
        }
        windows
    }

    fn list(windows: &[Window]) -> String {
        windows.iter().map(|w| w.name() + "\n").collect()
    }

    const HIDDEN: &str = "a password or administrator dialog is open: only the user can answer it\n";

    /// The one window whose name has the words, or the text that says why there is not one.
    fn one(bus: &Bus, ask: &mut Asker, wanted: &str) -> Result<Window, Result<String, String>> {
        let (open, hidden) = bus.windows().map_err(Err)?;
        let mut found = matching(open, wanted);
        match found.len() {
            0 if hidden => Err(Err(format!("no open window matches. {HIDDEN}"))),
            0 => Err(Err("no open window matches; call desktop with action windows, or start the program with open".into())),
            1 => Ok(found.remove(0)),
            // Titles are content too.
            _ => Err(ask
                .permit(Action::App, "list windows", Risk::Routine, "several windows match; send their titles to the model?")
                .map(|()| format!("several windows match; name one of them by more words:\n{}", list(&found)))),
        }
    }

    pub(super) fn run(call: &mut Call, args: &Value) -> Result<String, String> {
        let action = args["action"].as_str().ok_or("missing string argument 'action'")?;
        let (vision, cancel) = (call.chat.vision(), call.cancel);
        let mut ask = Asker { policy: &call.chat.policy, logged: &mut call.chat.logged, approve: &mut *call.approve, cancel };
        let wanted = args["window"].as_str().filter(|w| !w.trim().is_empty());
        let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
        const UNREAD: &str = "no window was read yet; call desktop with action read first";
        match action {
            "windows" => {
                ask.permit(Action::App, "list windows", Risk::Routine, "send the titles of your open windows to the model?")?;
                let (windows, hidden) = Bus::connect()?.windows()?;
                let note = if hidden { HIDDEN } else { "" };
                Ok(if windows.is_empty() { format!("no windows found\n{note}") } else { list(&windows) + note })
            }
            "read" | "screenshot" => {
                if action == "screenshot" && !vision {
                    return Err("this model does not take pictures. Use read for the window's controls and commands, or key; if it has none, ask the user to do this step".into());
                }
                if action == "read" {
                    // If this read shows no list, the old numbers must not be used for it.
                    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                let bus = Bus::connect()?;
                let window = match (wanted, last) {
                    (Some(wanted), _) => match one(&bus, &mut ask, wanted) {
                        Ok(window) => window,
                        Err(said) => return said,
                    },
                    (None, Some(last)) if action == "screenshot" => last.window,
                    _ => return Err("missing string argument 'window'".into()),
                };
                if action == "screenshot" {
                    bus.guard(&window, cancel)?;
                }
                let target = format!("{action} window {}", window.name());
                let what = if action == "read" { "its text" } else { "the picture" };
                ask.permit(Action::App, &target, Risk::Routine, &format!("{target} and send {what} to the model?"))?;
                if action == "read" {
                    return bus.show(window, args["find"].as_str().unwrap_or_default(), cancel);
                }
                bus.photograph(window)
            }
            "click" | "type" | "key" if !args["control"].is_null() => {
                let Last { window, parts, controls, .. } = last.ok_or(UNREAD)?;
                let (i, control) = pick(&controls, args)?;
                let key = args["key"].as_str().unwrap_or_default();
                match action {
                    "type" => drop(typed(args)?),
                    "key" if !matches!(key, "Enter" | "Space") => return Err("on a control only Enter and Space can be pressed, as its own action; leave control out to send a key to the window".into()),
                    _ => {}
                }
                let bus = Bus::connect()?;
                let (target, shown) = describe(action, control, args);
                let target = format!("{target} in {}", window.name());
                let enters = enters(action, args);
                let risk = if control.confirm(action, key) || !enters.is_empty() { Risk::Always } else { Risk::Routine };
                ask.permit(Action::App, &target, risk, &format!("{shown}{enters} in {} and send the new state to the model?", window.name()))?;
                bus.use_part(&window, action, &parts[i], control, args)?;
                Ok(format!("done: {target}\n{}", bus.after(&window, vision, cancel)?))
            }
            "click" | "type" | "key" => {
                let Last { window, picture, .. } = last.ok_or(UNREAD)?;
                let strokes = match action {
                    "key" => vec![x11::stroke(args["key"].as_str().ok_or("missing string argument 'key'")?)?],
                    "type" => x11::typing(typed(args)?),
                    _ => Vec::new(),
                };
                let at = if action == "key" { None } else { Some(place(picture, args)?) };
                let bus = Bus::connect()?;
                let (x, id) = bus.reach(&window)?;
                bus.guard(&window, cancel)?;
                let what = match at {
                    None => format!("press {}", line(args["key"].as_str().unwrap_or_default(), 20)),
                    Some(_) => format!("{action} at {}, {}", args["x"], args["y"]),
                };
                let text = if action == "type" { format!(" the text {:?}", line(args["text"].as_str().unwrap_or_default(), 300)) } else { String::new() };
                let target = format!("{what} in {}", window.name());
                // What lies there, or what the keys mean to this program, is not known here.
                let harmless = action == "key" && matches!(args["key"].as_str(), Some("Tab" | "Escape" | "Home" | "End" | "PageUp" | "PageDown" | "ArrowLeft" | "ArrowRight" | "ArrowUp" | "ArrowDown"));
                let risk = if harmless { Risk::Routine } else { Risk::Always };
                ask.permit(Action::App, &target, risk, &format!("bring {} to the front, {what}{text}{}, and send the new state to the model?", window.name(), enters(action, args)))?;
                // The window can change while the question is open.
                if !bus.windows()?.0.iter().any(|w| w.is(&window) && w.x == window.x && w.title == window.title) {
                    return Err("that window closed or changed since it was seen; read it again".into());
                }
                bus.guard(&window, cancel)?;
                if let Some((left, top)) = at {
                    x.click(id, left, top)?;
                }
                if !strokes.is_empty() {
                    x.press(id, &strokes)?;
                }
                Ok(format!("done: {target}\n{}", bus.after(&window, vision, cancel)?))
            }
            _ => Err("action must be windows, read, click, type, key or screenshot".into()),
        }
    }

    /// What a question adds when the text has line breaks: typed as keys, each one is an Enter, which can send a form
    /// or a message.
    fn enters(action: &str, args: &Value) -> &'static str {
        let breaks = action == "type" && args["text"].as_str().is_some_and(|t| t.contains('\n'));
        if breaks { " (its line breaks can act as Enter)" } else { "" }
    }

    /// The place in the window that x and y in the last picture mean: the middle of that pixel.
    fn place(picture: Option<(usize, u32, u32)>, args: &Value) -> Result<(i16, i16), String> {
        let (factor, width, height) = picture.ok_or("give control, a number from the last list; x and y need a screenshot first")?;
        let along = |key: &str, size: u32| {
            let n = args[key].as_u64().filter(|n| *n < size.into()).ok_or_else(|| format!("{key} must be a number from 0 to {}", size.saturating_sub(1)))?;
            i16::try_from(n as usize * factor + factor / 2).map_err(|e| e.to_string())
        };
        Ok((along("x", width)?, along("y", height)?))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn the_parent_process_is_read_past_any_program_name() {
            assert_eq!(parent("12 (a) b) S 34 12 12 0"), Some(34));
            assert_eq!(parent("garbage"), None);
            assert!(ancestors().len() > 1);
        }

        #[test]
        fn a_place_in_the_picture_is_scaled_back_and_bounded() {
            let at = |picture, args: Value| place(picture, &args);
            assert_eq!(at(Some((2, 100, 50)), json!({"x": 10, "y": 49})), Ok((21, 99)));
            for bad in [json!({"x": 100, "y": 0}), json!({"x": 0, "y": -1}), json!({"x": 1})] {
                assert!(at(Some((1, 100, 50)), bad).is_err());
            }
            assert!(!enters("type", &json!({"text": "hi\n"})).is_empty() && enters("type", &json!({"text": "hi"})).is_empty());
            assert!(at(None, json!({"x": 1, "y": 1})).unwrap_err().contains("screenshot first"));
        }

        #[test]
        fn password_askers_and_our_own_processes_are_off_limits() {
            assert!(ancestors().into_iter().all(off_limits) && off_limits(0) && !terminal(std::process::id()));
            assert!(password_dialog("Authentication Required") && password_dialog("Enter password") && !password_dialog("Untitled"));
        }

        #[test]
        fn a_click_is_the_action_named_like_one() {
            let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert_eq!(choose(&names(&["menu", "Press"])), Some(1));
            assert_eq!(choose(&names(&["expand"])), Some(0));
            assert_eq!(choose(&[]), None);
        }

        #[test]
        fn a_window_is_found_by_phrase_before_single_words() {
            let node = Node { bus: ":1.1".into(), path: OwnedObjectPath::try_from("/a").unwrap() };
            let window = |app: &str, title: &str| Window { pid: 1, x: None, node: Some(node.clone()), app: app.into(), title: title.into() };
            let all = vec![window("python3", "Probe 4"), window("app", "Probe 3"), window("files", "Home")];
            let found = |q: &str| matching(all.clone(), q).into_iter().map(|w| w.title).collect::<Vec<_>>();
            assert_eq!(found("probe 3"), ["Probe 3"]);
            assert_eq!(found("home files"), ["Home"]);
            assert_eq!(found("probe").len(), 2);
            assert!(found("mail").is_empty());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::Mode;
    use crate::tools::ChatTools;
    use std::sync::atomic::AtomicBool;

    fn control(role: &str, label: &str, value: &str, secret: bool) -> Control {
        Control { role: role.into(), label: label.into(), value: value.into(), secret, risky: false }.tidy()
    }

    #[test]
    fn controls_are_numbered_from_one_and_cannot_forge_a_line() {
        let list = [control("button", "OK\n2. button \"Fake\"", "", false), control("text", "Password", "hunter2", true), control("text", "Name", "Ada", false)];
        let out = numbered(&list);
        assert_eq!(out.lines().count(), 3, "{out}");
        assert!(out.lines().nth(2).unwrap().starts_with("3. text \"Name\" = \"Ada\"") && !out.contains("hunter2"), "{out}");
        assert_eq!(pick(&list, &json!({"control": 3})).unwrap().0, 2);
        for bad in [json!({}), json!({"control": 0}), json!({"control": 4}), json!({"control": -1})] {
            assert!(pick(&list, &bad).is_err(), "{bad}");
        }
        assert!(pick(&list, &json!({"control": 2})).unwrap_err().contains("password"));
        assert!(pick(&[control("disabled button", "Off", "", false)], &json!({"control": 1})).unwrap_err().contains("disabled"));
    }

    #[test]
    fn a_step_that_cannot_be_undone_is_confirmed_even_when_its_label_is_cut() {
        for label in ["Send", "_Pay now", "Delete file", "Sign in", "Log In", "Uninstall", "Buy it", "Submit", ""] {
            assert!(control("button", label, "", false).confirm("click", ""), "{label}");
        }
        assert!(control("button", &format!("{} delete", "x ".repeat(60)), "", false).confirm("click", ""));
        assert!(control("submit button", "Continue", "", false).confirm("click", ""));
        for label in ["Apply", "Cancel", "7", "Display", "Search"] {
            assert!(!control("button", label, "", false).confirm("click", ""), "{label}");
        }
        let field = control("text", "Name", "", false);
        assert!(control("text", "", &"x".repeat(300), false).confirm("type", "") && !field.confirm("type", "") && !field.confirm("key", "Space") && field.confirm("key", "Enter"));
    }

    #[test]
    fn typed_text_is_in_the_question_and_not_in_the_log() {
        let (target, shown) = describe("type", &control("text", "Name", "", false), &json!({"text": "private words"}));
        assert!(shown.contains("private words") && !target.contains("private words"));
    }

    /// Through the chat's own entry point: every mode but plan asks or allows, and a refused question stops the call.
    #[test]
    fn modes_decide_open_desktop_and_browser() {
        let base = std::env::temp_dir().join(format!("bribey-desktop-test-{}", std::process::id()));
        std::fs::create_dir_all(base.join("ws")).unwrap();
        std::fs::write(base.join("ws/a.html"), "x").unwrap();
        let calls = [
            ("desktop", json!({"action": "windows"})),
            ("open", json!({"target": "a.html"})),
            ("open", json!({"target": "https://example.com/?q=token"})),
            ("browser", json!({"action": "open", "url": "https://example.com"})),
        ];
        for (mode, want) in [(Mode::Ask, 1), (Mode::AcceptEdits, 1), (Mode::Plan, 0)] {
            let mut t = ChatTools::new(&base.join("ws"), mode, Some(&base.join("home"))).unwrap();
            for (name, args) in &calls {
                let mut asked = 0;
                let out = t.run(name, args, &mut |_| { asked += 1; false }, &AtomicBool::new(false));
                let why = out.unwrap_err();
                assert!(asked == want && why.contains(if want == 1 { "did not approve" } else { "plan mode" }), "{} {name}: {why}", mode.name());
            }
        }
        // A protected file is not put on the screen, where `desktop` could read it.
        std::fs::write(base.join("ws/.env"), "KEY=1").unwrap();
        let mut open = ChatTools::new(&base.join("ws"), Mode::DontAsk, Some(&base.join("home"))).unwrap();
        assert!(open.run("open", &json!({"target": ".env"}), &mut |_| panic!("asked"), &AtomicBool::new(false)).unwrap_err().contains("denied"));
        // What is confirmed even here: a file that can run a script, and the first use of the open internet.
        let mut t = ChatTools::new(&base.join("ws"), Mode::DontAsk, Some(&base.join("home"))).unwrap();
        for (name, args) in [&calls[1], &calls[3]] {
            let mut asked = 0;
            assert!(t.run(name, args, &mut |_| { asked += 1; false }, &AtomicBool::new(false)).is_err() && asked == 1, "{name}");
        }
        for bad in ["file:///etc/passwd", "http://user:pw@example.com/", "javascript:alert(1)", "about:blank"] {
            let out = t.run("browser", &json!({"action": "open", "url": bad}), &mut |_| panic!("asked"), &AtomicBool::new(false));
            assert!(out.is_err(), "{bad}");
        }
        assert!(t.run("open", &json!({"target": "mailto://x"}), &mut |_| panic!("asked"), &AtomicBool::new(false)).is_err());
        let log = std::fs::read_to_string(base.join("home/audit.log")).unwrap();
        assert!(log.contains("https://example.com/") && !log.contains("token"), "{log}");
        std::fs::remove_dir_all(base).unwrap();
    }
}
