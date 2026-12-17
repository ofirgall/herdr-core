//! `hc resume report|clear`: the signed OSC 7577 reports that `protocol` verifies.
use super::protocol::{self, Action, LIMIT, OPEN};
use crate::platform::{self, ProcessState};

const MAX_WORDS: usize = 64;
const MAX_LEVELS: usize = 64;

/// The bytes to write to the terminal in one go: the report for `pid`, signed with its terminal's token.
pub(crate) fn frame(token: &str, pid: u32, time: u64, action: &Action) -> Result<Vec<u8>, String> {
    let mut body = format!("pid={pid}:time={time}");
    match action {
        Action::Clear => body.push_str(":clear=1"),
        Action::Set { argv, cwd, session } => {
            if argv.is_empty() {
                return Err("give the command to run again after `--`".into());
            }
            if argv.len() > MAX_WORDS {
                return Err(format!("a resume command has at most {MAX_WORDS} words"));
            }
            if !protocol::command(&argv[0]) {
                return Err(format!(
                    "{:?}: the command is a plain name or an absolute path, not starting with -",
                    argv[0]
                ));
            }
            let words: Vec<_> = argv.iter().map(|word| crate::put::encode(word.as_bytes())).collect();
            body.push_str(&format!(":argv={}", words.join(",")));
            if let Some(dir) = cwd {
                if !std::path::Path::new(dir).is_absolute() {
                    return Err(format!("--cwd {dir:?}: give an absolute folder"));
                }
                body.push_str(&format!(":cwd={}", crate::put::encode(dir.as_bytes())));
            }
            if let Some(session) = session {
                body.push_str(&format!(":session={}", crate::put::encode(session.to_string().as_bytes())));
            }
        }
    }
    body.push_str(&format!(":mac={}", protocol::mac(body.as_bytes(), token)));
    if OPEN.len() + body.len() + 2 > LIMIT {
        return Err("the resume command is too long".into());
    }
    // What core would make of it: anything it would not accept (control characters) is refused here.
    let reads = protocol::authenticate(body.as_bytes(), token, time).and_then(|report| report.action);
    if reads.as_ref() != Some(action) {
        return Err("the resume command has characters a report cannot carry".into());
    }
    Ok([OPEN, body.as_bytes(), b"\x1b\\"].concat())
}

/// The process a report names: `pid`, else the nearest ancestor of `caller` named like one of `names`
/// (executable name, launch name or argv[0] basename, without `.exe`), else its parent.
pub(crate) fn owner(pid: Option<u32>, names: &[String], caller: u32) -> Result<u32, String> {
    let parent = |pid| match platform::resume_process(pid) {
        ProcessState::Alive(p) => Some(p.parent).filter(|parent| *parent != 0),
        _ => None,
    };
    let running = |pid| matches!(platform::resume_process(pid), ProcessState::Alive(_));
    if let Some(pid) = pid {
        return if running(pid) { Ok(pid) } else { Err(format!("process {pid} is not running")) };
    }
    let mut next = parent(caller);
    if names.is_empty() {
        return next.filter(|p| running(*p)).ok_or_else(|| "the parent process is not running".into());
    }
    let wanted: Vec<_> = names.iter().map(|name| name.strip_suffix(".exe").unwrap_or(name)).collect();
    for _ in 0..MAX_LEVELS {
        let Some(pid) = next else { break };
        let named = |name: Option<String>| name.is_some_and(|name| wanted.contains(&name.as_str()));
        if named(platform::process_exe_name(pid))
            || named(platform::process_launch_name(pid))
            || named(platform::process_argv0_name(pid))
        {
            return Ok(pid);
        }
        next = parent(pid).filter(|up| *up != pid);
    }
    Err(format!("no ancestor named {}", wanted.join(" or ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "private-token";

    fn set(argv: &[&str], cwd: Option<&str>) -> Action {
        Action::Set { argv: argv.iter().map(|s| s.to_string()).collect(), cwd: cwd.map(Into::into), session: None }
    }

    fn body(frame: &[u8]) -> &[u8] {
        frame.strip_prefix(OPEN).unwrap().strip_suffix(b"\x1b\\").unwrap()
    }

    #[test]
    #[ignore = "a child for a_process_environment_is_read_from_outside"]
    fn sleeper() {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }

    #[test]
    #[cfg(unix)]
    fn a_process_environment_is_read_from_outside() {
        // This test binary, not /bin/sleep: macOS hides the environment of Apple's own binaries.
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "resume::report::tests::sleeper", "--quiet"])
            .env("HC_ENV_PROBE", "found it")
            .stdout(std::process::Stdio::null())
            .stdin(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let value = crate::platform::process_env(pid, "HC_ENV_PROBE");
        let missing = crate::platform::process_env(pid, "HC_ENV_PROBE_NOT_SET");
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(value.as_deref(), Some("found it"));
        assert_eq!(missing, None);
        assert_eq!(crate::platform::process_env(u32::MAX - 1, "PATH"), None);
    }

    #[test]
    fn a_report_authenticates_under_its_token_only() {
        let cwd = if cfg!(windows) { "C:\\repo" } else { "/repo" };
        for action in
            [set(&["claude", "--resume", "42", "two words", ""], Some(cwd)), set(&["/bin/x"], None), Action::Clear]
        {
            let frame = frame(TOKEN, 77, 1_795_543_200, &action).unwrap();
            let report = protocol::authenticate(body(&frame), TOKEN, 1_795_543_200).unwrap();
            assert_eq!((report.pid, report.time), (77, 1_795_543_200));
            assert_eq!(report.action, Some(action));
            assert!(protocol::authenticate(body(&frame), "other-token", 1_795_543_200).is_none());
        }
        let mut stream = protocol::Stream::default();
        let frame = frame(TOKEN, 1, 5, &Action::Clear).unwrap();
        assert_eq!(stream.feed(&frame).len(), 1, "core's scanner finds it");
    }

    #[test]
    fn a_session_is_signed_into_the_report_and_older_frames_still_read() {
        let session = Some("claude:abc".parse().unwrap());
        let action = Action::Set { argv: vec!["claude".into(), "--resume".into(), "abc".into()], cwd: None, session };
        let sent = frame(TOKEN, 77, 1_795_543_200, &action).unwrap();
        let text = String::from_utf8(body(&sent).to_vec()).unwrap();
        assert!(text.contains(":session=Y2xhdWRlOmFiYw=="), "{text}");
        let read = |text: &str| protocol::authenticate(text.as_bytes(), TOKEN, 1_795_543_200).unwrap().action;
        assert_eq!(read(&text), Some(action));
        let tampered = text.replace("Y2xhdWRlOmFiYw==", "Y2xhdWRlOmV2aWw=");
        assert!(protocol::authenticate(tampered.as_bytes(), TOKEN, 1_795_543_200).is_none(), "the MAC covers it");
        let without = frame(TOKEN, 77, 1_795_543_200, &set(&["claude"], None)).unwrap();
        assert!(!String::from_utf8_lossy(&without).contains("session="));
        assert!(read(std::str::from_utf8(body(&without)).unwrap()).is_some());
    }

    #[test]
    fn commands_core_would_refuse_are_refused_before_sending() {
        let many: Vec<_> = (0..65).map(|_| "a").collect();
        for (action, why) in [
            (set(&[], None), "nothing to run"),
            (set(&["-x"], None), "starts with -"),
            (set(&["./x"], None), "relative path"),
            (set(&["dir/x"], None), "relative path"),
            (set(&many, None), "65 words"),
            (set(&["x", "line\nbreak"], None), "control character"),
            (set(&["x"], Some("rel")), "relative cwd"),
            (set(&["x", &"a".repeat(9000)], None), "too long"),
        ] {
            assert!(frame(TOKEN, 1, 5, &action).is_err(), "{why}");
        }
        assert!(frame(TOKEN, 1, 5, &set(&many[..64], None)).is_ok());
    }

    #[test]
    fn a_process_is_named_by_its_executable() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_stem().unwrap().to_str().unwrap();
        assert_eq!(platform::process_exe_name(std::process::id()).as_deref(), Some(name));
        assert_eq!(platform::process_exe_name(u32::MAX - 1), None);
    }

    #[cfg(unix)]
    #[test]
    fn the_owner_is_a_pid_the_nearest_named_ancestor_or_the_parent() {
        use std::process::{Command, Stdio};
        let me = std::process::id();
        assert_eq!(owner(Some(me), &[], 1).unwrap(), me);
        assert!(owner(Some(u32::MAX - 1), &[], 1).unwrap_err().contains("not running"));
        let parent = |pid| match platform::resume_process(pid) {
            ProcessState::Alive(p) => p.parent,
            _ => panic!("gone"),
        };
        assert_eq!(owner(None, &[], me).unwrap(), parent(me));

        // sh -c 'sleep; true' keeps sh as sleep's parent; the first `sh` ancestor of sleep is that sh.
        let mut sh = Command::new("sh").args(["-c", "sleep 30; true"]).stdout(Stdio::null()).spawn().unwrap();
        let sleep = children_of(sh.id());
        let sh_name = platform::process_exe_name(sh.id()).unwrap();
        assert_eq!(owner(None, &["nothing-by-this-name".into(), sh_name], sleep).unwrap(), sh.id());
        assert_eq!(owner(None, &[], sleep).unwrap(), sh.id());
        let error = owner(None, &["nothing-by-this-name".into()], sleep).unwrap_err();
        assert_eq!(error, "no ancestor named nothing-by-this-name");
        let _ = sh.kill();
        let _ = sh.wait();
    }

    #[cfg(unix)]
    #[test]
    fn a_program_started_through_a_symlink_is_found_by_the_symlinks_name() {
        use std::process::{Command, Stdio};
        let dir = std::env::temp_dir().join(format!("hc-link-{}", platform::random_hex()));
        std::fs::create_dir(&dir).unwrap();
        let link_name = format!("linked-{}", &platform::random_hex()[..8]);
        let link = dir.join(&link_name);
        std::os::unix::fs::symlink(std::fs::canonicalize("/bin/sh").unwrap(), &link).unwrap();
        let mut sh = Command::new(&link).args(["-c", "sleep 30; true"]).stdout(Stdio::null()).spawn().unwrap();
        let sleep = children_of(sh.id());
        let found = (platform::process_argv0_name(sh.id()), platform::process_exe_name(sh.id()));
        assert_eq!(found.0.as_deref(), Some(link_name.as_str()), "argv[0]'s basename");
        assert_ne!(found.1.as_deref(), Some(link_name.as_str()), "the executable has its own name");
        assert_eq!(owner(None, std::slice::from_ref(&link_name), sleep).unwrap(), sh.id());
        assert_eq!(platform::process_argv0_name(u32::MAX - 1), None);
        let _ = sh.kill();
        let _ = sh.wait();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    fn children_of(parent: u32) -> u32 {
        for _ in 0..200 {
            let out = std::process::Command::new("pgrep").args(["-P", &parent.to_string()]).output().unwrap();
            if let Some(pid) =
                String::from_utf8_lossy(&out.stdout).split_whitespace().next().and_then(|p| p.parse().ok())
            {
                return pid;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("sh started nothing");
    }
}
