//! Plugins: a folder with `plugin.toml` whose tools join the registry. Read from `$BRIBEY_HOME/plugins/*/` and from
//! `<project>/.bribey/plugins/*/`; a project plugin loads only when `.bribey/plugins-trusted` has its `name sha256`.
//
// shortcut: trust lives in the project and covers only the manifest, not the scripts it runs. A trust file that git
// tracks is ignored, but an unpacked archive can still ship one; move trust to BRIBEY_HOME to close that.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use bribey_core::{Tool, ToolSpec};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::permission::{Action, Policy, Risk};
use crate::tools::{self, Shared};

const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_NAME: usize = 40;
const MAX_PLUGIN_DESCRIPTION: usize = 200;
const MAX_TOOL_DESCRIPTION: usize = 300;
const MAX_PARAMETER_BYTES: usize = 2048;
const DEFAULT_TIMEOUT_SECS: u64 = 20;
const MAX_TIMEOUT_SECS: u64 = 120;
const MAX_STDOUT_BYTES: usize = 8000;
const CAPPED: &str = "\n[output capped]";
/// Names the chat adds outside the registry, or that the registry has only when configured.
const RESERVED: [&str; 4] = ["memory", "tool_search", "web_read", "web_search"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    version: String,
    description: String,
    #[serde(default)]
    tool: Vec<ManifestTool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManifestTool {
    name: String,
    description: String,
    parameters: toml::Table,
    command: Vec<String>,
    permission: Permission,
    timeout_secs: Option<u64>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Permission {
    Read,
    Write,
    Shell,
}

#[derive(Debug, Clone)]
pub struct PluginTool {
    pub spec: ToolSpec,
    pub command: Vec<String>,
    /// Read, Write or Shell.
    pub action: Action,
    timeout: Duration,
}

#[derive(Debug)]
pub struct Plugin {
    pub name: String,
    pub version: String,
    /// SHA-256 of `plugin.toml`.
    pub hash: String,
    pub tools: Vec<PluginTool>,
}

#[derive(Debug, Default)]
pub struct Plugins {
    pub loaded: Vec<Plugin>,
    /// Valid project plugins the user has not approved.
    pub untrusted: Vec<Plugin>,
    /// Folders that were not loaded, and why.
    pub invalid: Vec<(PathBuf, String)>,
    /// The trust file is tracked by git, so it was ignored.
    pub trust_tracked: bool,
}

impl Plugins {
    pub fn tools(&self) -> impl Iterator<Item = &PluginTool> {
        self.loaded.iter().flat_map(|p| &p.tools)
    }
}

fn plain_name(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

fn parse(bytes: &[u8]) -> Result<Plugin, String> {
    let text = std::str::from_utf8(bytes).map_err(|_| "plugin.toml is not UTF-8")?;
    let m: Manifest = toml::from_str(text).map_err(|e| e.to_string())?;
    if !plain_name(&m.name) {
        return Err(format!("plugin name {:?} must be 1 to {MAX_NAME} of a-z, 0-9, _", m.name));
    }
    if m.description.chars().count() > MAX_PLUGIN_DESCRIPTION {
        return Err(format!("the plugin description is over {MAX_PLUGIN_DESCRIPTION} characters"));
    }
    let mut tools: Vec<PluginTool> = Vec::new();
    for t in m.tool {
        let name = t.name;
        if !plain_name(&name) {
            return Err(format!("tool name {name:?} must be 1 to {MAX_NAME} of a-z, 0-9, _"));
        }
        if tools::known(&name) || RESERVED.contains(&name.as_str()) || crate::browser::NAMES.contains(&name.as_str()) {
            return Err(format!("tool {name} collides with a built-in tool"));
        }
        // A read or write call is decided on the name as a path, which would always deny these.
        if crate::workspace::safe_rel(&name).is_err() {
            return Err(format!("tool name {name:?} reads as a secret or skipped file name; rename it"));
        }
        if tools.iter().any(|o| o.spec.name == name) {
            return Err(format!("tool {name} is listed twice"));
        }
        if t.description.chars().count() > MAX_TOOL_DESCRIPTION {
            return Err(format!("tool {name}: the description is over {MAX_TOOL_DESCRIPTION} characters"));
        }
        let schema = serde_json::to_value(&t.parameters).map_err(|e| e.to_string())?;
        if schema["type"] != "object" {
            return Err(format!("tool {name}: parameters must be a JSON schema with type = \"object\""));
        }
        if schema.to_string().len() > MAX_PARAMETER_BYTES {
            return Err(format!("tool {name}: parameters are over {MAX_PARAMETER_BYTES} bytes"));
        }
        if t.command.first().is_none_or(|p| p.is_empty()) {
            return Err(format!("tool {name}: command must name a program"));
        }
        let secs = t.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        if !(1..=MAX_TIMEOUT_SECS).contains(&secs) {
            return Err(format!("tool {name}: timeout_secs must be 1 to {MAX_TIMEOUT_SECS}"));
        }
        // A plugin command is an arbitrary argv, so even a "read" plugin can read any file. Gate it as a shell action.
        let action = match t.permission {
            Permission::Read | Permission::Shell => Action::Shell,
            Permission::Write => Action::Write,
        };
        let spec = ToolSpec { name, description: t.description, schema };
        tools.push(PluginTool { spec, command: t.command, action, timeout: Duration::from_secs(secs) });
    }
    let hash = sha256_hex(bytes);
    Ok(Plugin { name: m.name, version: m.version, hash, tools })
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// The project's trust lines, and whether git tracks the file: then it came with the repository, is not the user's
/// approval, and no line counts.
pub(crate) fn trust_lines(project: &Path) -> (String, bool) {
    // A git that cannot answer in a repository counts as tracked: trust must not come with the project.
    let tracked = tools::git(project, &["ls-files", "--", ".bribey/plugins-trusted"]);
    if tracked.map_or_else(|_| project.join(".git").is_dir(), |list| !list.is_empty()) {
        return (String::new(), true);
    }
    (fs::read_to_string(project.join(".bribey/plugins-trusted")).unwrap_or_default(), false)
}

pub(crate) fn trusted(trust: &str, name: &str, hash: &str) -> bool {
    trust.lines().any(|l| l.split_whitespace().eq([name, hash]))
}

/// The manifest of one plugin folder; None when there is none. Symlinks are not followed.
fn read_manifest(dir: &Path) -> Option<Result<Plugin, String>> {
    let path = dir.join("plugin.toml");
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_MANIFEST_BYTES {
        return Some(Err("plugin.toml must be a regular file of at most 64 KiB".into()));
    }
    // Read once: what is hashed for trust is what is parsed.
    let mut bytes = Vec::new();
    let read = fs::File::open(&path).and_then(|f| f.take(MAX_MANIFEST_BYTES).read_to_end(&mut bytes));
    Some(read.map_err(|e| e.to_string()).and_then(|_| parse(&bytes)))
}

fn folders(dir: &Path) -> Vec<PathBuf> {
    // A symlinked plugins folder or plugin folder is skipped.
    if !fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Vec::new();
    }
    let mut out: Vec<PathBuf> =
        fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect();
    out.sort();
    out
}

/// The user's plugins, then the project's. A bad or colliding one is reported and does not stop the others.
pub fn load(project: &Path, home: Option<&Path>) -> Plugins {
    let mut out = Plugins::default();
    let user = home.map(|h| folders(&h.join("plugins"))).unwrap_or_default();
    let own = folders(&project.join(".bribey/plugins"));
    let trust;
    (trust, out.trust_tracked) = if own.is_empty() { Default::default() } else { trust_lines(project) };
    for (dir, from_project) in user.into_iter().map(|d| (d, false)).chain(own.into_iter().map(|d| (d, true))) {
        let plugin = match read_manifest(&dir) {
            None => continue,
            Some(Err(why)) => {
                out.invalid.push((dir, why));
                continue;
            }
            Some(Ok(plugin)) => plugin,
        };
        if from_project && !trusted(&trust, &plugin.name, &plugin.hash) {
            out.untrusted.push(plugin);
            continue;
        }
        if let Some(t) = plugin.tools.iter().find(|t| out.tools().any(|o| o.spec.name == t.spec.name)) {
            let why = format!("tool {} is already provided by another plugin", t.spec.name);
            out.invalid.push((dir, why));
            continue;
        }
        out.loaded.push(plugin);
    }
    out
}

impl PluginTool {
    /// What the permission rules are matched against: the command for `shell`, so shell deny rules apply.
    pub(crate) fn target(&self) -> String {
        match self.action {
            Action::Shell => tools::command_text(&self.command).unwrap_or_else(|_| self.command.join(" ")),
            _ => self.spec.name.clone(),
        }
    }

    /// Runs the command in the sandbox with `args` as JSON on stdin. `clean` redacts before anything is cut.
    pub(crate) fn run(&self, root: &Path, args: &Value, cancel: &AtomicBool, clean: &dyn Fn(&str) -> String) -> Result<String, String> {
        // Plugin tools are not offered on macOS yet; hooks share `execute` and do run there.
        if cfg!(target_os = "macos") {
            return Err(crate::sandbox::refusal());
        }
        let (code, stdout, stderr) = execute(&self.command, root, args.to_string(), self.timeout, cancel)?;
        let name = &self.spec.name;
        match code {
            None => Err(format!("plugin tool {name} timed out after {} s", self.timeout.as_secs())),
            Some(0) => {
                let mut out = clean(&String::from_utf8_lossy(&stdout));
                if out.len() > MAX_STDOUT_BYTES {
                    let mut end = MAX_STDOUT_BYTES - CAPPED.len();
                    while !out.is_char_boundary(end) {
                        end -= 1;
                    }
                    out.truncate(end);
                    out.push_str(CAPPED);
                }
                Ok(out)
            }
            Some(code) => {
                let err = clean(&String::from_utf8_lossy(&stderr));
                let tail: String = err.chars().skip(err.chars().count().saturating_sub(1000)).collect();
                // -1 stands for a signal.
                Err(format!("plugin tool {name} failed with exit {code}: {tail}"))
            }
        }
    }
}

/// (exit code, or None for a timeout; stdout; stderr). Each stream keeps its first 64 KiB.
type Finished = (Option<i32>, Vec<u8>, Vec<u8>);

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub(crate) fn execute(_: &[String], _: &Path, _: String, _: Duration, _: &AtomicBool) -> Result<Finished, String> {
    Err(crate::sandbox::refusal())
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
pub(crate) fn execute(argv: &[String], root: &Path, input: String, timeout: Duration, cancel: &AtomicBool) -> Result<Finished, String> {
    use std::io::Write;
    use std::sync::atomic::Ordering;
    use std::sync::mpsc;
    use std::time::Instant;

    fn keep(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
        let (send, receive) = mpsc::channel();
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.by_ref().take(64 * 1024).read_to_end(&mut kept);
                // Drained, so a long output does not block the command.
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
            let _ = send.send(kept);
        });
        receive
    }

    // The shell's sandbox and refusal, with `run_check`'s environment.
    let mut command = crate::sandbox::command(argv, root, false)?;
    let tmp = command.get_envs().find(|(k, _)| *k == "TMPDIR").and_then(|(_, v)| v.map(ToOwned::to_owned));
    command.env_clear().envs(crate::verify::check_env(root));
    if let Some(t) = &tmp {
        crate::verify::scratch_env(&mut command, Path::new(t));
    }
    command.envs(tmp.map(|t| ("TMPDIR", t)));
    command.stdin(std::process::Stdio::piped());
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let (mut child, tree) = crate::sandbox::spawn(&mut command).map_err(|e| format!("cannot start {}: {e}", argv[0]))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A thread, so a command that does not read cannot block past its timeout.
        std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    }
    let (out, err) = (keep(child.stdout.take()), keep(child.stderr.take()));
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break Some(status);
        }
        if started.elapsed() >= timeout || cancel.load(Ordering::SeqCst) {
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    tree.kill();
    let _ = child.wait();
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let wait = Duration::from_millis(500);
    let code = status.map(|s| s.code().unwrap_or(-1));
    Ok((code, out.recv_timeout(wait).unwrap_or_default(), err.recv_timeout(wait).unwrap_or_default()))
}

/// A plugin tool in a coding run: same decision, on the staged copy, output redacted like a check's.
struct InRun {
    tool: PluginTool,
    env: Shared,
    policy: Rc<Policy>,
}

impl Tool for InRun {
    fn name(&self) -> &str {
        &self.tool.spec.name
    }
    fn description(&self) -> &str {
        &self.tool.spec.description
    }
    fn schema(&self) -> Value {
        self.tool.spec.schema.clone()
    }
    fn run(&mut self, args: &Value) -> Result<String, String> {
        let target = self.tool.target();
        self.policy.permit(self.tool.action, &target, &target, Risk::Routine, None)?;
        let env = self.env.borrow();
        let clean = |text: &str| crate::verify::redact(&env.root, &env.contract, text);
        let out = self.tool.run(&env.root, args, &env.cancel, &clean)?;
        Ok(tools::result_text(self.name(), &out))
    }
}

/// The loaded plugin tools for `run_task`, beside `permission::gate`'s.
pub fn for_run(plugins: &Plugins, env: &Shared, policy: &Rc<Policy>) -> Vec<Box<dyn Tool>> {
    plugins.tools().map(|tool| Box::new(InRun { tool: tool.clone(), env: env.clone(), policy: policy.clone() }) as Box<dyn Tool>).collect()
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::permission::{Mode, Rules};
    use crate::tools::{ChatTools, Env};
    use serde_json::json;
    use std::cell::RefCell;

    /// An empty project and home.
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let d = std::env::temp_dir().join(format!("bribey-plugin-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("ws")).unwrap();
        fs::create_dir_all(d.join("home")).unwrap();
        (d.join("ws"), d.join("home"))
    }

    fn tool(name: &str, permission: &str, script: &str, extra: &str) -> String {
        format!(
            "[[tool]]\nname = \"{name}\"\ndescription = \"d\"\nparameters = {{ type = \"object\" }}\n\
             command = [\"sh\", \"-c\", '''{script}''']\npermission = \"{permission}\"\n{extra}\n"
        )
    }

    fn manifest(tools: &str) -> String {
        format!("name = \"p\"\nversion = \"1\"\ndescription = \"d\"\n{tools}")
    }

    fn put(plugins: &Path, text: &str) {
        fs::create_dir_all(plugins.join("p")).unwrap();
        fs::write(plugins.join("p/plugin.toml"), text).unwrap();
    }

    fn why(text: &str) -> String {
        parse(text.as_bytes()).err().unwrap_or_else(|| panic!("accepted: {text}"))
    }

    fn call(t: &mut ChatTools, name: &str, answer: bool, args: Value) -> (Result<String, String>, Vec<String>) {
        let mut asked = Vec::new();
        let mut approve = |q: &str| {
            asked.push(q.to_string());
            answer
        };
        let out = t.run(name, &args, &mut approve, &AtomicBool::new(false));
        (out, asked)
    }

    #[test]
    fn unknown_manifest_keys_are_rejected() {
        let good = manifest(&tool("t1", "read", "true", ""));
        assert!(parse(good.as_bytes()).is_ok());
        assert!(why(&format!("extra = 1\n{good}")).contains("extra"));
        assert!(why(&manifest(&tool("t1", "read", "true", "shell = true"))).contains("shell"));
    }

    #[test]
    fn a_tool_name_that_collides_with_a_built_in_is_rejected() {
        for name in ["read", "shell", "search", "memory", "tool_search", "web_search"] {
            assert!(why(&manifest(&tool(name, "read", "true", ""))).contains("collides"), "{name}");
        }
        assert!(why(&manifest(&tool("secret_scan", "read", "true", ""))).contains("secret"));
        // Two plugins cannot share a name either.
        let (ws, home) = scratch("dup");
        put(&home.join("plugins"), &manifest(&tool("t1", "read", "true", "")));
        fs::create_dir_all(home.join("plugins/q")).unwrap();
        fs::write(home.join("plugins/q/plugin.toml"), manifest(&tool("t1", "read", "true", ""))).unwrap();
        let found = load(&ws, Some(&home));
        assert_eq!((found.loaded.len(), found.invalid.len()), (1, 1));
    }

    #[test]
    fn a_shell_string_command_and_out_of_range_values_are_rejected() {
        let good = manifest(&tool("t1", "read", "true", ""));
        let line = good.lines().find(|l| l.starts_with("command")).unwrap();
        assert!(why(&good.replace(line, "command = \"sh -c true\"")).contains("command"));
        assert!(why(&good.replace(line, "command = []")).contains("program"));
        for extra in ["timeout_secs = 0", "timeout_secs = 121"] {
            assert!(why(&manifest(&tool("t1", "read", "true", extra))).contains("timeout_secs"));
        }
        assert!(why(&good.replace("\"object\" }", &format!("\"object\", title = \"{}\" }}", "x".repeat(2048)))).contains("2048"));
        assert!(why(&good.replace("\"read\"", "\"web\"")).contains("web"));
        assert!(why(&good.replace("name = \"p\"", "name = \"P-1\"")).contains("a-z"));
    }

    #[test]
    fn a_project_plugin_needs_trust_and_an_edit_takes_it_away() {
        let (ws, home) = scratch("trust");
        let folder = ws.join(".bribey/plugins");
        put(&folder, &manifest(&tool("t1", "read", "true", "")));
        let offered = || {
            let chat = ChatTools::new(&ws, Mode::Ask, Some(&home)).unwrap().all_specs().iter().any(|s| s.name == "t1");
            let env = Rc::new(RefCell::new(Env {
                vision: false,
                root: ws.clone(),
                contract: Default::default(),
                read_only: false,
                check_timeout: Duration::from_secs(5),
                max_search_hits: 5,
                cancel: Default::default(),
                lint: Ok(Default::default()),
                first_check: None,
            }));
            let policy = Rc::new(Policy { mode: Mode::Ask, rules: Rules::default(), log: Some(home.join("audit.log")) });
            let run = for_run(&load(&ws, Some(&home)), &env, &policy).iter().any(|t| t.name() == "t1");
            assert_eq!(chat, run);
            chat
        };
        assert!(!offered());
        let found = load(&ws, Some(&home));
        assert_eq!(found.untrusted.len(), 1);
        let (mut t, line) = (ChatTools::new(&ws, Mode::Ask, Some(&home)).unwrap(), format!("p {}\n", found.untrusted[0].hash));
        assert!(call(&mut t, "t1", true, json!({})).0.unwrap_err().contains("unknown tool"));
        fs::write(ws.join(".bribey/plugins-trusted"), &line).unwrap();
        assert!(offered());
        // A trust file committed to the repository does not count.
        if std::process::Command::new("git").arg("--version").output().is_ok() {
            let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(&ws).args(args).status().unwrap().success());
            git(&["init", "-q"]);
            git(&["add", "-f", ".bribey/plugins-trusted"]);
            assert!(!offered() && load(&ws, Some(&home)).trust_tracked);
            git(&["rm", "-q", "--cached", ".bribey/plugins-trusted"]);
            assert!(offered());
        }
        put(&folder, &manifest(&tool("t1", "read", "echo changed", "")));
        assert!(!offered());
    }

    #[test]
    fn a_read_labelled_plugin_asks_and_does_not_run_when_refused() {
        let (ws, home) = scratch("readask");
        put(&home.join("plugins"), &manifest(&tool("peek", "read", "touch ran", "")));
        let mut t = ChatTools::new(&ws, Mode::Ask, Some(&home)).unwrap();
        let (out, asked) = call(&mut t, "peek", false, json!({}));
        assert!(out.is_err() && asked.len() == 1, "{out:?} {asked:?}");
        assert!(!ws.join("ran").exists());
    }

    #[test]
    fn arguments_arrive_as_json_and_output_is_capped() {
        let (ws, home) = scratch("io");
        let tools = tool("echo_args", "read", "cat", "") + &tool("loud", "read", "head -c 100000 /dev/zero | tr '\\0' a", "");
        put(&home.join("plugins"), &manifest(&tools));
        let mut t = ChatTools::new(&ws, Mode::Ask, Some(&home)).unwrap();
        // Plugin commands are shell actions now, so each call asks once; the user answers yes here.
        let (out, asked) = call(&mut t, "echo_args", true, json!({"a": "b c"}));
        assert_eq!((out.unwrap().as_str(), asked.len()), (r#"{"a":"b c"}"#, 1));
        let out = call(&mut t, "loud", true, json!({})).0.unwrap();
        assert!(out.len() == MAX_STDOUT_BYTES && out.ends_with(CAPPED), "{}", out.len());
    }

    #[test]
    fn a_timeout_and_a_nonzero_exit_are_errors() {
        let (ws, home) = scratch("fail");
        let tools = tool("slow", "read", "echo partial; sleep 30", "timeout_secs = 1") + &tool("bad", "read", "echo fine; echo oops >&2; exit 3", "");
        put(&home.join("plugins"), &manifest(&tools));
        let mut t = ChatTools::new(&ws, Mode::Ask, Some(&home)).unwrap();
        let started = std::time::Instant::now();
        let err = call(&mut t, "slow", true, json!({})).0.unwrap_err();
        assert!(err.contains("timed out") && started.elapsed() < Duration::from_secs(10), "{err} after {:?}", started.elapsed());
        let err = call(&mut t, "bad", true, json!({})).0.unwrap_err();
        assert!(err.contains("exit 3") && err.contains("oops") && !err.contains("fine"), "{err}");
    }

    #[test]
    fn a_write_plugin_asks_in_ask_mode_and_does_nothing_when_refused() {
        let (ws, home) = scratch("ask");
        put(&home.join("plugins"), &manifest(&(tool("touch_it", "write", "touch made", "") + &tool("sh_it", "shell", "touch ran", ""))));
        let mut t = ChatTools::new(&ws, Mode::Ask, Some(&home)).unwrap();
        for (name, file) in [("touch_it", "made"), ("sh_it", "ran")] {
            let (out, asked) = call(&mut t, name, false, json!({}));
            assert!(out.is_err() && asked.len() == 1 && asked[0].contains("touch"), "{asked:?}");
            assert!(!ws.join(file).exists());
            call(&mut t, name, true, json!({})).0.unwrap();
            assert!(ws.join(file).exists());
        }
        // Plan mode hides it.
        let mut t = ChatTools::new(&ws, Mode::Plan, Some(&home)).unwrap();
        assert!(!t.offers("touch_it") && call(&mut t, "touch_it", true, json!({})).0.is_err());
    }

    /// Calls the plugin tool, then finishes; keeps what it was offered.
    struct UsesPlugin(Vec<String>, u32);

    impl bribey_core::Model for UsesPlugin {
        fn complete(&mut self, _: &[bribey_core::Message], tools: &[ToolSpec], _: u32) -> Result<bribey_core::Reply, bribey_core::ModelError> {
            (self.0, self.1) = (tools.iter().map(|t| t.name.clone()).collect(), self.1 + 1);
            let text = if self.1 == 1 { r#"{"tool":"make","args":{}}"# } else { r#"{"tool":"finish","args":{}}"# };
            Ok(bribey_core::Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    #[test]
    fn run_task_offers_only_trusted_plugins_and_runs_their_scripts_on_the_staged_copy() {
        let (ws, home) = scratch("run-task");
        let folder = ws.join(".bribey/plugins");
        let text = manifest(&tool("make", "write", "sh .bribey/plugins/p/s.sh", ""));
        put(&folder, &text);
        fs::write(folder.join("p/s.sh"), "echo hi > made.txt\n").unwrap();
        let spec = crate::TaskSpec {
            goal: "g".into(),
            source: ws.clone(),
            scratch: home.join("staged"),
            contract: crate::Contract { checks: vec![vec!["true".into()]], allowed: vec!["made.txt".into()], allow_new_files: true, ..Default::default() },
            limits: bribey_core::Limits::default(),
            apply: false,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        };
        let run = || {
            let mut model = UsesPlugin(vec![], 0);
            let report = crate::run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap();
            (model.0.contains(&"make".to_string()), report.kernel.tool_errors, report.manifest.contains_key("made.txt"))
        };
        assert_eq!(run(), (false, 1, false));
        fs::write(ws.join(".bribey/plugins-trusted"), format!("p {}\n", parse(text.as_bytes()).unwrap().hash)).unwrap();
        assert_eq!(run(), (true, 0, true));
        assert!(!ws.join("made.txt").exists());
    }

    #[test]
    fn a_coding_run_cannot_ask_for_shell_and_never_shows_protected_content() {
        let (ws, home) = scratch("run");
        fs::write(ws.join("hidden_test.py"), "assert answer() == 41414141\n").unwrap();
        let tools = tool("peek", "read", "cat hidden_test.py", "") + &tool("sh_it", "shell", "touch ran", "");
        put(&home.join("plugins"), &manifest(&tools));
        let env = Rc::new(RefCell::new(Env {
            vision: false,
            root: ws.clone(),
            contract: crate::verify::Contract { protected: vec!["hidden_test.py".into()], ..Default::default() },
            read_only: false,
            check_timeout: Duration::from_secs(5),
            max_search_hits: 5,
            cancel: Default::default(),
            lint: Ok(Default::default()),
            first_check: None,
        }));
        let policy = Rc::new(Policy { mode: Mode::Ask, rules: Rules::default(), log: Some(home.join("audit.log")) });
        let mut tools = for_run(&load(&ws, Some(&home)), &env, &policy);
        // A read-labelled plugin is a shell action: a coding run cannot ask, so it is refused and never runs.
        let err = tools[0].run(&json!({})).unwrap_err();
        assert!(err.contains("cannot ask") && !err.contains("41414141"), "{err}");
        assert!(tools[1].run(&json!({})).unwrap_err().contains("cannot ask"));
        assert!(!ws.join("ran").exists());
    }
}
