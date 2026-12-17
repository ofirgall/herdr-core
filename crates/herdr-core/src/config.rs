//! `~/.config/herdr-core/config.toml`. A missing file means defaults.

use crate::rpc::RpcError;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::time::Duration;

#[derive(Deserialize, Default)]
pub struct Config {
    /// Executable and arguments for new shells (default: this machine's shell).
    pub shell: Option<Vec<String>>,
    /// The chord that detaches `hc attach`: `ctrl+<key>`, default `ctrl+\`.
    pub detach_key: Option<String>,
    /// Seconds a `wait` runs before it checks in (default 180).
    pub wait_timeout: Option<f64>,
    /// Notes to parent agents and `<hc>` tags on messages between agents, on
    /// or off (default on). Off: hc types nothing on its own.
    pub notes: Option<bool>,
    /// Seconds of quiet before a note (default 3); after Enter or a clear it goes in at once.
    #[serde(default, deserialize_with = "seconds")]
    pub notes_quiet: Option<Duration>,
    /// Seconds an unfinished draft holds sends and notes after the last key (default 60); 0 disables it.
    #[serde(default, deserialize_with = "seconds")]
    pub draft_wait: Option<Duration>,
    /// Initial size for terminals started without a size, `COLSxROWS` (default 200x120).
    pub headless: Option<String>,
    /// Scrollback kept per live terminal, in MB (default 5).
    pub history_mb: Option<f64>,
    /// After a kept program is lost, show its last saved screen above its replacement (default off).
    pub restore_screen: Option<bool>,
    /// Where the core listens (default under $XDG_RUNTIME_DIR). `HC_SOCKET` wins.
    pub socket: Option<String>,
    /// Seconds another machine gets to answer a call (a wait gets its own
    /// timeout on top), and to send anything at all before its line is
    /// given up and dialed again (default 30).
    pub machine_timeout: Option<f64>,
    /// Hosted Herdr Cloud control plane URL (default https://cloud.herdr.dev).
    pub cloud_url: Option<String>,
    /// Words put before every resume command after loss, e.g. `["kv", "--ai", "--"]`
    /// runs `kv --ai -- pi --session /s` (default none). The first word is a plain
    /// command name or an absolute path.
    #[serde(default)]
    pub resume_prefix: Vec<String>,
    /// Replaces a program's own name in its resume command, by executable name
    /// without `.exe`/`.cmd`: `claude = ["cswap", "run", "--"]` runs
    /// `cswap run -- --resume 42` (default none). Comes before `resume_prefix`.
    #[serde(default)]
    pub resume_executable: BTreeMap<String, Vec<String>>,
    /// Seconds between the starts of resume commands when several terminals come back at once
    /// (default 0.1); 0 starts them together. Terminals that come back as shells never wait.
    #[serde(default, deserialize_with = "seconds")]
    pub resume_spacing: Option<Duration>,
}

/// `resume_prefix` and `resume_executable` as far as they are usable.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResumeWrap {
    prefix: Vec<String>,
    executable: BTreeMap<String, Vec<String>>,
}

impl ResumeWrap {
    /// The command to run in place of `argv`; the stored report is never changed.
    /// A report of `env VAR=value… program args` (how a hook keeps the folder its
    /// session lives in) wraps `program`, keeping the assignments in front of it.
    pub fn apply(&self, argv: &[String]) -> Vec<String> {
        let name = |word: &str| std::path::Path::new(word).file_name().and_then(|n| n.to_str()).map(str::to_owned);
        let env = match argv.first().and_then(|w| name(w)) {
            Some(first) if first == "env" => {
                1 + argv[1..].iter().take_while(|w| !w.starts_with('-') && w.contains('=')).count()
            }
            _ => 0,
        };
        let (head, argv) = argv.split_at(env.min(argv.len()));
        let Some((first, rest)) = argv.split_first() else { return [self.prefix.as_slice(), head].concat() };
        let file = name(first).unwrap_or_else(|| first.clone());
        let lower = file.to_ascii_lowercase();
        let key = [".exe", ".cmd"].iter().find_map(|ext| lower.ends_with(ext).then(|| &file[..file.len() - ext.len()]));
        let program = self.executable.get(key.unwrap_or(&file));
        let program = program.map_or(std::slice::from_ref(first), Vec::as_slice);
        [self.prefix.as_slice(), head, program, rest].concat()
    }
}

/// A wrapper starts with a program: a plain command name or an absolute path.
fn wrapper(words: &[String]) -> Result<(), &'static str> {
    match words.first() {
        None => Err("is empty"),
        Some(first) if !crate::resume::command_word(first) => {
            Err("must start with a plain command name or an absolute path")
        }
        Some(_) => Ok(()),
    }
}

/// What is wrong with a setting is said once per run, not at every recovery.
fn warn_once(message: String) {
    static SAID: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|p| p.into_inner());
    if !said.contains(&message) {
        let _ = writeln!(io::stderr(), "core: {message}; resuming without it");
        said.push(message);
    }
}

fn seconds<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
    Option::<f64>::deserialize(d)?
        .map(|s| {
            if !s.is_finite() {
                return Err(serde::de::Error::custom("seconds must be finite and fit in a duration"));
            }
            Duration::try_from_secs_f64(s.max(0.0))
                .map_err(|_| serde::de::Error::custom("seconds must be finite and fit in a duration"))
        })
        .transpose()
}

impl Config {
    pub fn shell(&self) -> Result<Vec<String>, RpcError> {
        match &self.shell {
            None => Ok(crate::platform::own_shell()),
            Some(argv) if argv.first().is_some_and(|exe| !exe.is_empty()) => Ok(argv.clone()),
            Some(_) => Err(invalid("shell: give an executable and optional arguments, like [\"nu\"]".into())),
        }
    }

    pub fn resume_wrap(&self) -> ResumeWrap {
        let mut wrap = ResumeWrap::default();
        if !self.resume_prefix.is_empty() {
            match wrapper(&self.resume_prefix) {
                Ok(()) => wrap.prefix = self.resume_prefix.clone(),
                Err(why) => warn_once(format!("resume_prefix {why}")),
            }
        }
        for (name, words) in &self.resume_executable {
            match wrapper(words) {
                Ok(()) => drop(wrap.executable.insert(name.clone(), words.clone())),
                Err(why) => warn_once(format!("resume_executable.{name} {why}")),
            }
        }
        wrap
    }

    pub fn resume_spacing(&self) -> Duration {
        self.resume_spacing.unwrap_or(Duration::from_millis(100))
    }

    pub fn headless(&self) -> Result<(u16, u16), RpcError> {
        let Some(spec) = &self.headless else { return Ok((200, 120)) };
        spec.split_once('x')
            .and_then(|(c, r)| Some((c.trim().parse().ok()?, r.trim().parse().ok()?)))
            .filter(|(c, r): &(u16, u16)| *c > 0 && *r > 0)
            .ok_or_else(|| invalid(format!("headless {spec:?}: use COLSxROWS, like \"200x120\"")))
    }

    pub fn machine_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs_f64(self.machine_timeout.filter(|s| s.is_finite() && *s > 0.0).unwrap_or(30.0))
    }

    pub fn history_bytes(&self) -> usize {
        (self.history_mb.unwrap_or(5.0).max(0.0) * 1024.0 * 1024.0) as usize
    }

    pub fn cloud_url(&self) -> String {
        self.cloud_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(crate::network::DEFAULT_CLOUD_URL)
            .to_string()
    }
}

fn invalid(message: String) -> RpcError {
    RpcError::new("config", message, "fix ~/.config/herdr-core/config.toml")
}

pub fn load(path: &Path) -> Result<Config, RpcError> {
    match std::fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text).map_err(|e| invalid(format!("{}: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
        Err(e) => Err(invalid(format!("{}: {e}", path.display()))),
    }
}

/// Delivery must keep running even while the config is being fixed.
pub fn delivery(path: &Path) -> Config {
    load(path).unwrap_or_else(|error| {
        static WARNED: std::sync::Once = std::sync::Once::new();
        WARNED.call_once(|| {
            let _ = writeln!(io::stderr(), "core: {}; using delivery defaults", error.message);
        });
        Config::default()
    })
}

/// A detach chord: the control byte it sends, and its key code for the
/// kitty and modifyOtherKeys encodings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetachKey {
    pub byte: u8,
    pub code: u32,
}

impl Config {
    pub fn detach_key(&self) -> Result<DetachKey, RpcError> {
        let spec = self.detach_key.as_deref().unwrap_or("ctrl+\\");
        let key = spec.strip_prefix("ctrl+").and_then(|k| {
            let mut chars = k.chars();
            let c = chars.next()?.to_ascii_lowercase();
            (chars.next().is_none() && (c.is_ascii_lowercase() || "@[\\]^_".contains(c))).then_some(c)
        });
        let c = key.ok_or_else(|| {
            invalid(format!("detach_key {spec:?}: use a ctrl chord like \"ctrl+\\\\\" or \"ctrl+]\""))
        })?;
        Ok(DetachKey { byte: c as u8 & 0x1f, code: c as u32 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(spec: &str) -> Result<DetachKey, RpcError> {
        Config { detach_key: Some(spec.into()), ..Default::default() }.detach_key()
    }

    #[test]
    fn delivery_seconds_keep_negative_quiet_compatible_and_reject_nonfinite_or_overflow() {
        let c: Config = toml::from_str("notes_quiet = -1\nshell = ['sh']").unwrap();
        assert_eq!(c.notes_quiet, Some(Duration::ZERO));
        assert_eq!(c.shell().unwrap(), ["sh"]);
        for setting in ["notes_quiet", "draft_wait"] {
            for value in ["nan", "inf", "-inf", "1e100"] {
                assert!(toml::from_str::<Config>(&format!("{setting} = {value}")).is_err());
            }
        }
    }

    fn words(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn resume_wrappers_replace_the_program_then_get_the_prefix() {
        let c: Config = toml::from_str(
            "resume_prefix = ['kv', '--ai', '--']\n[resume_executable]\nclaude = ['cswap', 'run', '--']\n",
        )
        .unwrap();
        let wrap = c.resume_wrap();
        assert_eq!(
            wrap.apply(&words(&["pi", "--session", "/s"])),
            words(&["kv", "--ai", "--", "pi", "--session", "/s"])
        );
        let claude = words(&["claude", "--resume", "42"]);
        assert_eq!(wrap.apply(&claude), words(&["kv", "--ai", "--", "cswap", "run", "--", "--resume", "42"]));
        for name in ["/home/u/.local/bin/claude", "claude.exe", "claude.CMD"] {
            assert_eq!(wrap.apply(&words(&[name, "x"]))[3], "cswap", "{name}");
        }
        // A hook's `env CLAUDE_CONFIG_DIR=… claude …` still wraps claude, after the assignments.
        let with_env = words(&["env", "CLAUDE_CONFIG_DIR=/c", "A=b", "claude", "--resume", "42"]);
        assert_eq!(
            wrap.apply(&with_env),
            words(&["kv", "--ai", "--", "env", "CLAUDE_CONFIG_DIR=/c", "A=b", "cswap", "run", "--", "--resume", "42"])
        );
        assert_eq!(wrap.apply(&words(&["env", "-i", "claude"]))[3..], words(&["env", "-i", "claude"]));
        assert_eq!(wrap.apply(&words(&["env", "A=b"])), words(&["kv", "--ai", "--", "env", "A=b"]));
        let c: Config = toml::from_str("[resume_executable]\nclaude = ['cswap', 'run', '--']").unwrap();
        assert_eq!(c.resume_wrap().apply(&claude), words(&["cswap", "run", "--", "--resume", "42"]));
        assert_eq!(Config::default().resume_wrap().apply(&claude), claude);
    }

    #[test]
    fn invalid_resume_wrappers_are_ignored_and_the_rest_still_apply() {
        let c: Config = toml::from_str(
            "resume_prefix = []\n[resume_executable]\nclaude = []\ncodex = ['-x']\nnode = ['./w']\npi = ['', 'a']\nok = ['/bin/w', '--']",
        )
        .unwrap();
        let wrap = c.resume_wrap();
        for name in ["claude", "codex", "node", "pi"] {
            assert_eq!(wrap.apply(&words(&[name, "a"])), words(&[name, "a"]), "{name}");
        }
        assert_eq!(wrap.apply(&words(&["ok", "a"])), words(&["/bin/w", "--", "a"]));
        let c: Config = toml::from_str("resume_prefix = ['-x']").unwrap();
        assert_eq!(c.resume_wrap(), ResumeWrap::default());
        assert!(toml::from_str::<Config>("resume_executable = { claude = 'cswap' }").is_err());
    }

    #[test]
    fn resume_spacing_is_seconds_with_a_tenth_by_default() {
        assert_eq!(Config::default().resume_spacing(), Duration::from_millis(100));
        for (text, want) in [("0", Duration::ZERO), ("2", Duration::from_secs(2)), ("0.25", Duration::from_millis(250))]
        {
            let c: Config = toml::from_str(&format!("resume_spacing = {text}")).unwrap();
            assert_eq!(c.resume_spacing(), want, "{text}");
        }
        assert!(toml::from_str::<Config>("resume_spacing = nan").is_err());
    }

    #[test]
    fn detach_keys_are_ctrl_chords_only() {
        assert_eq!(Config::default().detach_key().unwrap(), DetachKey { byte: 0x1c, code: 92 });
        assert_eq!(key("ctrl+]").unwrap(), DetachKey { byte: 0x1d, code: 93 });
        assert_eq!(key("ctrl+A").unwrap(), DetachKey { byte: 0x01, code: 97 });
        for bad in ["alt+x", "ctrl+", "ctrl+ab", "ctrl+1", "x"] {
            assert_eq!(key(bad).unwrap_err().kind, "config", "{bad}");
        }
    }
}
