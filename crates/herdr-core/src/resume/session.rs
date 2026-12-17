//! Which agent conversation a terminal runs: the public part of a resume report (never its command).
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// `{agent, id}`: `claude:abc`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Eq, Serialize)]
pub struct Session {
    pub agent: String,
    pub id: String,
}

impl std::str::FromStr for Session {
    type Err = String;

    /// `agent:id`: both non-empty, no `:` in the agent (the id may hold them), no control characters.
    fn from_str(text: &str) -> Result<Self, String> {
        let bad = || format!("--session {text:?}: expected <agent>:<id>, both non-empty, no ':' in the agent");
        let (agent, id) = text.split_once(':').ok_or_else(bad)?;
        if agent.is_empty() || id.is_empty() || text.chars().any(char::is_control) {
            return Err(bad());
        }
        Ok(Self { agent: agent.into(), id: id.into() })
    }
}

impl std::fmt::Display for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.agent, self.id)
    }
}

fn base(word: &str) -> &str {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name.strip_suffix(".exe").unwrap_or(name)
}

/// What `argv` runs, with `env` and `cswap run <account> --` taken off: the program's name and its arguments.
/// Behind `cswap` the program is the report's owner (`owner`), which `cswap` starts.
fn program<'a>(mut argv: &'a [String], owner: Option<&'a str>) -> Option<(&'a str, &'a [String])> {
    loop {
        let (first, rest) = argv.split_first()?;
        match base(first) {
            "env" => {
                let mut rest = rest;
                while let Some((word, next)) = rest.split_first() {
                    rest = match word.as_str() {
                        "--" => {
                            rest = next;
                            break;
                        }
                        "-u" | "-C" | "-S" | "--unset" | "--chdir" => next.get(1..)?,
                        w if w.starts_with('-') || w.split_once('=').is_some_and(|(k, _)| !k.is_empty()) => next,
                        _ => break,
                    };
                }
                argv = rest;
            }
            "cswap" => {
                let [run, _account, tail @ ..] = rest else { return None };
                let args = tail.strip_prefix(&["--".to_string()])?;
                return (run == "run").then_some(owner.map(|name| (base(name), args))?);
            }
            name => return Some((name, rest)),
        }
    }
}

/// The value after `flag` (`--flag id` or `--flag=id`) among `args`.
fn flag<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if names.contains(&arg.as_str()) {
            return args.next().map(String::as_str);
        }
        if let Some((name, value)) = arg.split_once('=')
            && names.contains(&name)
        {
            return Some(value);
        }
    }
    None
}

/// The conversation a known resume command runs: `claude … --resume <id>`, `codex resume <id>`,
/// `pi --session <id>`, also behind `env …` and `cswap run <account> --` (then `owner` names the agent).
pub(crate) fn derive(argv: &[String], owner: Option<&str>) -> Option<Session> {
    let (agent, args) = program(argv, owner)?;
    let id = match agent {
        "claude" => flag(args, &["--resume", "-r"]),
        "pi" => flag(args, &["--session"]),
        "codex" => args.strip_prefix(&["resume".to_string()]).and_then(|rest| rest.first()).map(String::as_str),
        _ => None,
    }?;
    format!("{agent}:{id}").parse().ok().filter(|_| !id.starts_with('-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(line: &str) -> Vec<String> {
        line.split_whitespace().map(Into::into).collect()
    }

    #[test]
    fn a_session_is_agent_colon_id() {
        let ok = "claude:abc".parse::<Session>().unwrap();
        assert_eq!((ok.agent.as_str(), ok.id.as_str(), ok.to_string().as_str()), ("claude", "abc", "claude:abc"));
        assert_eq!("pi:a:b".parse::<Session>().unwrap().id, "a:b", "the id keeps its colons");
        for bad in ["claude", "", ":abc", "claude:", ":", "a:b\nc"] {
            let error = bad.parse::<Session>().unwrap_err();
            assert!(error.contains("<agent>:<id>"), "{bad:?}: {error}");
        }
    }

    #[test]
    fn known_resume_commands_name_their_session() {
        let claude = |id: &str| Some(Session { agent: "claude".into(), id: id.into() });
        for (argv, owner, expected) in [
            ("claude --resume abc", None, claude("abc")),
            ("/usr/local/bin/claude --model x --resume abc --verbose", None, claude("abc")),
            ("claude --resume=abc", None, claude("abc")),
            ("env -u CLAUDE_CONFIG_DIR claude --resume abc", None, claude("abc")),
            ("env A=b -i claude --resume abc", None, claude("abc")),
            ("env -- claude --resume abc", None, claude("abc")),
            ("cswap run me@x.com -- --resume abc", Some("claude"), claude("abc")),
            ("env X=1 cswap run me@x.com -- --resume abc", Some("claude"), claude("abc")),
            ("cswap run me@x.com -- --resume abc", None, None),
            ("cswap run me@x.com --resume abc", Some("claude"), None),
            ("claude --resume", None, None),
            ("claude --resume --verbose", None, None),
            ("claude", None, None),
            ("codex resume y", None, Some(Session { agent: "codex".into(), id: "y".into() })),
            ("codex resume --last", None, None),
            ("codex exec resume y", None, None),
            ("pi --session s1", None, Some(Session { agent: "pi".into(), id: "s1".into() })),
            ("nvim notes.md", None, None),
            ("env", None, None),
            ("env -u", None, None),
        ] {
            assert_eq!(derive(&words(argv), owner), expected, "{argv} (owner {owner:?})");
        }
    }
}
