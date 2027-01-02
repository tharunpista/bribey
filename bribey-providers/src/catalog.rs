//! Provider catalog: built-in entries from `catalog.toml`, merged with the user's `providers.toml`.
//! The user file wins by name, so any provider can be added or fixed without a code change.

use std::path::PathBuf;

use serde::Deserialize;

use crate::{Access, Profile, Wire};

const BUILTIN: &str = include_str!("catalog.toml");

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    provider: Vec<Entry>,
}

#[derive(Deserialize, Clone)]
struct Entry {
    name: String,
    access: String,
    wire: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    key_env: String,
    #[serde(default)]
    bin: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    login: Vec<String>,
    #[serde(default)]
    auth_file: String,
    #[serde(default)]
    status: Vec<String>,
    #[serde(default)]
    auth_header: String,
    #[serde(default)]
    model_path: String,
    /// -1 (the default) fits the model to free VRAM, 0 keeps it on the CPU.
    #[serde(default = "fit_gpu")]
    n_gpu_layers: i32,
    #[serde(default)]
    n_ctx: i32,
    #[serde(default)]
    token_cmd: Vec<String>,
    #[serde(default)]
    hint: String,
    #[serde(default)]
    unverified: bool,
    #[serde(default)]
    reasoning_effort: Option<String>,
    #[serde(default)]
    max_output_tokens: Option<u32>,
    #[serde(default)]
    vision: bool,
}

/// The built-in catalog only. Used when the user file cannot be read.
pub fn builtin() -> Vec<Profile> {
    parse(BUILTIN).unwrap_or_default()
}

/// Built-in entries with the user file applied. A user entry with an existing name replaces it.
pub fn load() -> Result<Vec<Profile>, String> {
    let mut profiles = parse(BUILTIN)?;
    if let Some(path) = user_path().filter(|p| p.exists()) {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        for user in parse(&text).map_err(|e| format!("{}: {e}", path.display()))? {
            match profiles.iter_mut().find(|p| p.name == user.name) {
                Some(slot) => *slot = user,
                None => profiles.push(user),
            }
        }
    }
    // CEO_LOCAL_URL points the built-in local route at another port without editing the file.
    if let (Ok(url), Some(local)) = (std::env::var("CEO_LOCAL_URL"), profiles.iter_mut().find(|p| p.name == "local")) {
        local.url = url;
    }
    Ok(profiles)
}

/// Where the user file lives: `$BRIBEY_PROVIDERS`, else `providers.toml` in `keys::config_dir()`.
pub fn user_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("BRIBEY_PROVIDERS") {
        return Some(PathBuf::from(p));
    }
    crate::keys::config_dir().map(|d| d.join("providers.toml"))
}

/// Expands a leading `~/` to the home directory.
pub fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), crate::keys::user_home()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}

fn fit_gpu() -> i32 {
    -1
}

fn parse(text: &str) -> Result<Vec<Profile>, String> {
    let file: File = toml::from_str(text).map_err(|e| e.to_string())?;
    file.provider.into_iter().map(to_profile).collect()
}

fn to_profile(e: Entry) -> Result<Profile, String> {
    let access = match e.access.as_str() {
        "api" => Access::Api,
        "local" => Access::Local,
        "subscription" => Access::Subscription,
        other => return Err(format!("{}: unknown access `{other}`", e.name)),
    };
    let wire = match e.wire.as_str() {
        "openai" => Wire::OpenAi,
        "anthropic" => Wire::Anthropic,
        "claude-cli" => Wire::ClaudeCli,
        "codex-cli" => Wire::CodexCli,
        "generic-cli" => Wire::GenericCli,
        "gguf" => Wire::Gguf,
        other => return Err(format!("{}: unknown wire `{other}`", e.name)),
    };
    if wire == Wire::GenericCli && e.bin.is_empty() {
        return Err(format!("{}: generic-cli needs `bin`", e.name));
    }
    Ok(Profile {
        name: e.name,
        access,
        wire,
        model: e.model,
        url: e.url,
        key_env: e.key_env,
        bin: e.bin,
        args: e.args,
        login: e.login,
        auth_file: e.auth_file,
        status: e.status,
        auth_header: e.auth_header,
        model_path: e.model_path,
        n_gpu_layers: e.n_gpu_layers,
        n_ctx: if e.n_ctx > 0 { e.n_ctx } else { 16384 },
        token_cmd: e.token_cmd,
        hint: e.hint,
        unverified: e.unverified,
        reasoning_effort: e.reasoning_effort,
        max_output_tokens: e.max_output_tokens,
        vision: e.vision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_route_that_omits_gpu_layers_fits_the_gpu() {
        let p = parse("[[provider]]\nname = \"m\"\naccess = \"local\"\nwire = \"gguf\"\n").unwrap();
        assert_eq!(p[0].n_gpu_layers, -1);
    }

    #[test]
    fn builtin_covers_api_local_and_subscription_routes() {
        let all = builtin();
        for name in ["local", "ollama", "openai", "anthropic", "deepseek", "moonshot", "gemini-api", "claude-sub", "codex-sub", "gemini-sub", "kimi-sub"] {
            assert!(all.iter().any(|p| p.name == name), "missing {name}");
        }
    }

    #[test]
    fn unconfirmed_clis_are_never_reported_ready() {
        for name in ["kimi-sub", "gemini-sub"] {
            let p = builtin().into_iter().find(|p| p.name == name).unwrap();
            assert!(p.unverified, "{name}");
            assert!(p.ready().unwrap_err().contains("not verified"), "{name}");
        }
    }

    #[test]
    fn unknown_access_and_wire_are_errors_not_silent() {
        let e = parse("[[provider]]\nname='x'\naccess='cloud'\nwire='openai'\n").unwrap_err();
        assert!(e.contains("unknown access"), "{e}");
        let e = parse("[[provider]]\nname='x'\naccess='api'\nwire='smoke'\n").unwrap_err();
        assert!(e.contains("unknown wire"), "{e}");
    }

    #[test]
    fn generic_cli_needs_a_bin() {
        let e = parse("[[provider]]\nname='x'\naccess='subscription'\nwire='generic-cli'\n").unwrap_err();
        assert!(e.contains("needs `bin`"), "{e}");
    }

    #[test]
    fn user_entry_replaces_builtin_by_name_and_adds_new_ones() {
        let mut profiles = parse(BUILTIN).unwrap();
        for user in parse("[[provider]]\nname='deepseek'\naccess='api'\nwire='openai'\nmodel='deepseek-reasoner'\nurl='https://x'\nkey_env='K'\n[[provider]]\nname='mine'\naccess='local'\nwire='openai'\nurl='http://127.0.0.1:9999/v1'\n").unwrap() {
            match profiles.iter_mut().find(|p| p.name == user.name) {
                Some(slot) => *slot = user,
                None => profiles.push(user),
            }
        }
        assert_eq!(profiles.iter().find(|p| p.name == "deepseek").unwrap().model, "deepseek-reasoner");
        assert!(profiles.iter().any(|p| p.name == "mine"));
    }

    #[test]
    fn every_builtin_entry_parses_and_api_entries_name_a_key() {
        let raw: File = toml::from_str(BUILTIN).unwrap();
        let all = builtin();
        assert_eq!(all.len(), raw.provider.len(), "a catalog entry failed to convert");
        for p in &all {
            // An API route names a key variable or a token command; none is a silent failure.
            if p.access == Access::Api {
                assert!(!p.key_env.is_empty() || !p.token_cmd.is_empty(), "{} has neither key_env nor token_cmd", p.name);
            }
        }
    }

    #[test]
    fn home_is_expanded_only_with_a_leading_tilde_slash() {
        assert_eq!(expand_home("/abs/x"), PathBuf::from("/abs/x"));
    }
}
