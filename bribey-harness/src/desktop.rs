//! `desktop`: reads and operates the windows of other applications through the accessibility bus (AT-SPI, Linux only).
//!
//! Every action goes to one element of one application. No key or mouse event is ever sent to the screen, where it
//! could land in whatever window the user is typing in.

#![cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]

use std::sync::atomic::AtomicBool;

use bribey_core::ToolSpec;
use serde_json::{json, Value};

use crate::permission::{sensitive_label, Asker};
#[cfg(target_os = "linux")]
use crate::permission::Risk;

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

pub fn spec() -> ToolSpec {
    let text = json!({"type": "string"});
    ToolSpec {
        name: "desktop".into(),
        description: "See and operate the open windows of any app. action: windows lists them; read lists one window's controls by number (window: words from its app or title; find: only controls whose label has this text); click, type (replaces the field's text) and key (Enter or Space) act on control, a number from the last list, and return the new state. Check it before you go on. Web pages: use browser_web.".into(),
        schema: json!({"type": "object", "properties": {"action": {"type": "string", "enum": ["windows", "read", "click", "type", "key"]}, "window": text, "find": text, "control": {"type": "integer"}, "text": text, "key": text}, "required": ["action"]}),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn call(_: &mut Asker, _: &Value, _: &AtomicBool) -> Result<String, String> {
    Err("desktop control is not supported yet on this system (only Linux)".into())
}

#[cfg(target_os = "linux")]
pub(crate) use linux::call;

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use zbus::blocking::{connection::Builder, Connection};
    use zbus::zvariant::{DynamicType, OwnedObjectPath, OwnedValue, Type};

    use super::*;
    use crate::permission::{password_label, Action};

    const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
    const ACTION: &str = "org.a11y.atspi.Action";
    const TEXT: &str = "org.a11y.atspi.Text";
    const EDITABLE: &str = "org.a11y.atspi.EditableText";
    // Numbers from AtspiRole and AtspiStateType.
    const ROLE_PANEL: u32 = 39;
    const ROLE_PASSWORD: u32 = 40;
    const ROLE_TERMINAL: u32 = 60;
    const STATE_EDITABLE: u32 = 7;
    const STATE_MULTI_LINE: u32 = 17;
    const STATE_SENSITIVE: u32 = 24;
    const STATE_SHOWING: u32 = 25;
    const STATE_READ_ONLY: u32 = 43;

    const CALL_TIMEOUT: Duration = Duration::from_secs(2);
    const READ_TIME: Duration = Duration::from_secs(8);
    const MAX_NODES: usize = 3000;
    const MAX_WINDOWS: usize = 50;
    /// Time for an app to show the result of an action.
    const SETTLE: Duration = Duration::from_millis(400);

    #[derive(Debug, Clone, PartialEq)]
    struct Node {
        bus: String,
        path: OwnedObjectPath,
    }

    #[derive(Debug, Clone)]
    struct Window {
        node: Node,
        app: String,
        title: String,
    }

    impl Window {
        fn name(&self) -> String {
            format!("{}: {:?}", self.app, self.title)
        }
    }

    /// The last window read: the numbers a later call uses. Static, since `ChatTools` lasts one turn.
    #[allow(clippy::type_complexity)]
    static LAST: Mutex<Option<(Window, Vec<Node>, Vec<Control>)>> = Mutex::new(None);

    struct Bus(Connection);

    impl Bus {
        fn connect() -> Result<Bus, String> {
            let fail = |e: zbus::Error| format!("the desktop's accessibility service is not available: {e}");
            let session = Builder::session().and_then(|b| b.method_timeout(CALL_TIMEOUT).build()).map_err(fail)?;
            let reply = session.call_method(Some("org.a11y.Bus"), "/org/a11y/bus", Some("org.a11y.Bus"), "GetAddress", &()).map_err(fail)?;
            let address: String = reply.body().deserialize().map_err(fail)?;
            Builder::address(address.as_str()).and_then(|b| b.method_timeout(CALL_TIMEOUT).build()).map(Bus).map_err(fail)
        }

        fn get<T, B>(&self, node: &Node, interface: &str, method: &str, body: &B) -> Result<T, String>
        where
            T: serde::de::DeserializeOwned + Type,
            B: serde::Serialize + DynamicType,
        {
            let fail = |_| "the window did not answer; read it again".to_string();
            let reply = self.0.call_method(Some(node.bus.as_str()), &node.path, Some(interface), method, body).map_err(fail)?;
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

        /// Every open window except those of Bribey's own terminal.
        fn windows(&self) -> Result<Vec<Window>, String> {
            let root = Node { bus: "org.a11y.atspi.Registry".into(), path: OwnedObjectPath::try_from("/org/a11y/atspi/accessible/root").map_err(|e| e.to_string())? };
            let daemon = Node { bus: "org.freedesktop.DBus".into(), path: OwnedObjectPath::try_from("/org/freedesktop/DBus").map_err(|e| e.to_string())? };
            let own = ancestors();
            let mut out = Vec::new();
            for app in self.children(&root) {
                // An app whose process is unknown could be our own terminal.
                let Ok(pid) = self.get::<u32, _>(&daemon, "org.freedesktop.DBus", "GetConnectionUnixProcessID", &app.bus) else { continue };
                if own.contains(&pid) {
                    continue;
                }
                let name = line(&self.property(&app, ACCESSIBLE, "Name"), MAX_LABEL);
                // The window manager's title bars: a second entry per window, Bribey's terminal included.
                if name == "mutter-x11-frames" {
                    continue;
                }
                for window in self.children(&app) {
                    if on(self.states(&window), STATE_SHOWING) && out.len() < MAX_WINDOWS {
                        let title = line(&self.property(&window, ACCESSIBLE, "Name"), MAX_LABEL);
                        out.push(Window { node: window, app: name.clone(), title });
                    }
                }
            }
            Ok(out)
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
            let secret = role == ROLE_PASSWORD || (editable && (password_label(&name) || password_label(&about)));
            let value = if has(TEXT) && !secret { self.get(node, TEXT, "GetText", &(0i32, MAX_VALUE as i32 + 1)).unwrap_or_default() } else { String::new() };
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
            let acts = !actions.is_empty() && !(blank && role == ROLE_PANEL);
            // GTK 4 gives menu entries no name; the shortcut is then the only hint.
            let shortcut = actions.iter().map(|a| a.2.trim()).find(|s| acts && !s.is_empty() && !s.contains("VoidSymbol"));
            let value = match shortcut {
                Some(keys) if blank && value.is_empty() => format!("shortcut {keys}"),
                _ => value,
            };
            if !acts && !editable && !secret && name.trim().is_empty() && value.trim().is_empty() {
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

        /// A control's own actions as (name, description, shortcut), in the order `DoAction` counts them.
        fn actions(&self, node: &Node) -> Vec<(String, String, String)> {
            self.get(node, ACTION, "GetActions", &()).unwrap_or_default()
        }

        fn read(&self, window: &Window, find: &str, cancel: &AtomicBool) -> Result<(Vec<Node>, Vec<Control>, bool), String> {
            let until = Instant::now() + READ_TIME;
            let find = find.to_lowercase();
            let (mut nodes, mut controls, mut seen) = (Vec::new(), Vec::<Control>::new(), 0);
            let mut stack = vec![window.node.clone()];
            while let Some(node) = stack.pop() {
                if cancel.load(Ordering::SeqCst) {
                    return Err("cancelled".into());
                }
                seen += 1;
                if seen > MAX_NODES || Instant::now() > until || controls.len() >= MAX_CONTROLS {
                    return Ok((nodes, controls, true));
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
                let control = if node == window.node { None } else { self.control(&node, role, states) };
                let secret = control.as_ref().is_some_and(|c| c.secret);
                if let Some(c) = control {
                    // A button's own caption is a label inside it.
                    let repeated = controls.last().is_some_and(|last| c.role == "label" && (last.label == c.label || last.label.starts_with(&format!("{} (", c.label))));
                    if !repeated && c.label.to_lowercase().contains(&find) {
                        nodes.push(node.clone());
                        controls.push(c);
                    }
                }
                if !secret {
                    stack.extend(self.children(&node).into_iter().rev());
                }
            }
            Ok((nodes, controls, false))
        }

        /// Reads the window, keeps its numbers for the next call and shows them.
        fn show(&self, window: Window, find: &str, cancel: &AtomicBool) -> Result<String, String> {
            let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
            *last = None;
            let (nodes, controls, cut) = self.read(&window, find, cancel)?;
            let mut out = format!("window {}\n{}", window.name(), numbered(&controls));
            if controls.is_empty() {
                out.push_str("no controls found: this app may not support accessibility\n");
            }
            if cut {
                out.push_str("[more controls not shown: read again with find]\n");
            }
            *last = Some((window, nodes, controls));
            Ok(out)
        }

        fn act(&self, action: &str, node: &Node, args: &Value) -> Result<(), String> {
            if action == "type" {
                let done: bool = self.get(node, EDITABLE, "SetTextContents", &typed(args)?).map_err(|_| "this control does not take text")?;
                return if done { Ok(()) } else { Err("the app did not accept the text".into()) };
            }
            let names: Vec<String> = self.actions(node).into_iter().map(|a| a.0).collect();
            let index = choose(&names).ok_or("this control cannot be clicked")?;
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

    /// This process and everything that started it, the terminal included.
    fn ancestors() -> Vec<u32> {
        let mut out = vec![std::process::id()];
        while let Some(parent) = out.last().and_then(|pid| std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()).and_then(|s| parent(&s)) {
            if parent <= 1 || out.contains(&parent) {
                break;
            }
            out.push(parent);
        }
        out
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

    pub(crate) fn call(ask: &mut Asker, args: &Value, cancel: &AtomicBool) -> Result<String, String> {
        let action = args["action"].as_str().ok_or("missing string argument 'action'")?;
        match action {
            "windows" => {
                ask.permit(Action::App, "list windows", Risk::Routine, "send the titles of your open windows to the model?")?;
                let windows = Bus::connect()?.windows()?;
                Ok(if windows.is_empty() { "no windows found".into() } else { list(&windows) })
            }
            "read" => {
                let wanted = args["window"].as_str().filter(|w| !w.trim().is_empty()).ok_or("missing string argument 'window'")?;
                let bus = Bus::connect()?;
                let found = matching(bus.windows()?, wanted);
                match found.as_slice() {
                    [] => Err("no open window matches; call desktop with action windows".into()),
                    [window] => {
                        let target = format!("read window {}", window.name());
                        ask.permit(Action::App, &target, Risk::Routine, &format!("{target} and send its text to the model?"))?;
                        bus.show(window.clone(), args["find"].as_str().unwrap_or_default(), cancel)
                    }
                    // Titles are content too.
                    _ => {
                        ask.permit(Action::App, "list windows", Risk::Routine, "several windows match; send their titles to the model?")?;
                        Ok(format!("several windows match; read one of them by more words:\n{}", list(&found)))
                    }
                }
            }
            "click" | "type" | "key" => {
                let last = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
                let (window, nodes, controls) = last.ok_or("no window was read yet; call desktop with action read first")?;
                let (i, control) = pick(&controls, args)?;
                let key = args["key"].as_str().unwrap_or_default();
                match action {
                    "type" => drop(typed(args)?),
                    "key" if !matches!(key, "Enter" | "Space") => return Err("only Enter and Space can be pressed in an app, as the control's own action; click another control instead".into()),
                    _ => {}
                }
                let bus = Bus::connect()?;
                let (target, shown) = describe(action, control, args);
                let target = format!("{target} in {}", window.name());
                let risk = if control.confirm(action, key) { Risk::Always } else { Risk::Routine };
                ask.permit(Action::App, &target, risk, &format!("{shown} in {} and send the new state to the model?", window.name()))?;
                // Looked up after the answer: the window can change while the question is open.
                let role: u32 = bus.get(&nodes[i], ACCESSIBLE, "GetRole", &())?;
                let states = bus.states(&nodes[i]);
                let now = bus.control(&nodes[i], role, states).filter(|_| on(states, STATE_SHOWING));
                if now.is_none_or(|now| !now.same(control)) {
                    return Err("that control changed since it was read; read the window again".into());
                }
                bus.act(action, &nodes[i], args)?;
                std::thread::sleep(SETTLE);
                let open = bus.windows()?;
                let others: Vec<Window> = open.iter().filter(|w| w.node.bus == window.node.bus && w.node != window.node).cloned().collect();
                let mut out = match open.iter().find(|w| w.node == window.node) {
                    Some(window) => bus.show(window.clone(), "", cancel)?,
                    None => "the window closed\n".into(),
                };
                if !others.is_empty() {
                    out.push_str(&format!("other windows of this app:\n{}", list(&others)));
                }
                Ok(format!("done: {target}\n{out}"))
            }
            _ => Err("action must be windows, read, click, type or key".into()),
        }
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
        fn a_click_is_the_action_named_like_one() {
            let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
            assert_eq!(choose(&names(&["menu", "Press"])), Some(1));
            assert_eq!(choose(&names(&["expand"])), Some(0));
            assert_eq!(choose(&[]), None);
        }

        #[test]
        fn a_window_is_found_by_phrase_before_single_words() {
            let node = Node { bus: ":1.1".into(), path: OwnedObjectPath::try_from("/a").unwrap() };
            let window = |app: &str, title: &str| Window { node: node.clone(), app: app.into(), title: title.into() };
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
    #[cfg_attr(not(target_os = "linux"), ignore = "desktop control and opening apps are Linux only so far")]
    fn modes_decide_open_desktop_and_browser_web() {
        let base = std::env::temp_dir().join(format!("bribey-desktop-test-{}", std::process::id()));
        std::fs::create_dir_all(base.join("ws")).unwrap();
        std::fs::write(base.join("ws/a.html"), "x").unwrap();
        let calls = [
            ("desktop", json!({"action": "windows"})),
            ("open", json!({"target": "a.html"})),
            ("open", json!({"target": "https://example.com/?q=token"})),
            ("browser_web", json!({"action": "open", "url": "https://example.com"})),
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
            let out = t.run("browser_web", &json!({"action": "open", "url": bad}), &mut |_| panic!("asked"), &AtomicBool::new(false));
            assert!(out.is_err(), "{bad}");
        }
        assert!(t.run("open", &json!({"target": "mailto://x"}), &mut |_| panic!("asked"), &AtomicBool::new(false)).is_err());
        let log = std::fs::read_to_string(base.join("home/audit.log")).unwrap();
        assert!(log.contains("https://example.com/") && !log.contains("token"), "{log}");
        std::fs::remove_dir_all(base).unwrap();
    }
}
