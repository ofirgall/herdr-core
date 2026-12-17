use super::Record;
use crate::platform;
use serde::{Deserialize, Serialize};
use std::io::{self, Read, Write};
use std::path::Path;

const MAX_FILE: u64 = 128 << 10;

#[derive(Deserialize, Serialize)]
struct Launch {
    argv: Vec<String>,
    cwd: String,
    shell: Vec<String>,
}

pub(super) fn prepare(
    state: &Path,
    id: u32,
    shell: &[String],
    fallback_cwd: &str,
    record: &Record,
    wrap: &crate::config::ResumeWrap,
) -> io::Result<(String, Vec<String>, String)> {
    platform::secure_state_dir(state)?;
    let is_dir = |path: &str| Path::new(path).is_dir();
    let cwd = if let Some(dir) = &record.reported_cwd {
        if !is_dir(dir) {
            return Err(io::ErrorKind::NotFound.into());
        }
        dir
    } else {
        record.owner_cwd.as_deref().filter(|dir| is_dir(dir)).unwrap_or(fallback_cwd)
    };
    let name = format!("resume-{id}-{}.json", platform::random_hex());
    let path = std::path::absolute(state)?.join(&name);
    let helper = platform::resume_executable()?;
    let argv =
        platform::resume_shell(shell, &helper, &path, record.ancestors.is_empty()).ok_or(io::ErrorKind::Unsupported)?;
    let launch = Launch { argv: wrap.apply(&record.argv), cwd: cwd.into(), shell: shell.to_vec() };
    let contents = serde_json::to_vec(&launch)?;
    let mut file = platform::private_file(&path)?;
    if let Err(error) = file.write_all(&contents) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok((name, argv, cwd.into()))
}

fn launch_name(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else { return false };
    let Some((id, nonce)) =
        name.strip_prefix("resume-").and_then(|s| s.strip_suffix(".json")).and_then(|s| s.split_once('-'))
    else {
        return false;
    };
    id.parse::<u32>().is_ok() && nonce.len() == 32 && nonce.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn remove_launch(state: &Path, name: Option<&str>) {
    let Some(name) = name.filter(|n| !n.chars().any(std::path::is_separator)) else { return };
    let path = state.join(name);
    if launch_name(&path) {
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("claim"));
    }
}

pub(super) fn remove_abandoned(state: &Path, active: impl Fn(&str) -> bool) {
    for item in std::fs::read_dir(state).into_iter().flatten().flatten() {
        let path = item.path();
        let json = path.with_extension("json");
        if path.extension().is_some_and(|ext| ext == "json" || ext == "claim")
            && launch_name(&json)
            && json.file_name().and_then(|s| s.to_str()).is_some_and(|name| !active(name))
        {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn claim(path: &Path) -> io::Result<Launch> {
    if !path.is_absolute() || !launch_name(path) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    platform::secure_state_dir(path.parent().ok_or(io::ErrorKind::InvalidInput)?)?;
    let claimed = path.with_extension("claim");
    platform::rename_noreplace(path, &claimed)?;
    let read = || -> io::Result<Launch> {
        let file = std::fs::File::open(&claimed)?;
        if !platform::private_launch_file(&file.metadata()?) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(serde_json::from_slice(&bytes)?)
    };
    let data = read();
    std::fs::remove_file(claimed)?;
    data
}

/// The program did not start: say so with the signed clear any program here could send, so the terminal
/// stops showing the conversation it kept for it. Best effort: a terminal without a token says nothing.
fn forget_session() {
    let Some(token) = std::env::var(super::TOKEN).ok().filter(|t| !t.is_empty()) else { return };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let pid = std::process::id();
    if let Ok(frame) = super::report_frame(&token, pid, now, &super::Action::Clear)
        && let Ok(mut terminal) = platform::report_terminal(pid)
    {
        let _ = terminal.write_all(&frame);
    }
}

pub(crate) fn helper(path: &Path, first: bool) -> i32 {
    let launch = claim(path).ok();
    if let Some(launch) = &launch
        && !launch.argv.is_empty()
        && std::env::set_current_dir(&launch.cwd).is_ok()
        && let Ok(code) = platform::run_resume(&launch.argv, &launch.cwd)
    {
        return code;
    }
    eprintln!("hc: could not resume the program");
    forget_session();
    if !first {
        return 1;
    }
    let shell = launch
        .map(|l| l.shell)
        .or_else(|| {
            let paths = crate::paths::Paths::from_env().ok()?;
            crate::config::load(&paths.config).ok()?.shell().ok()
        })
        .unwrap_or_else(platform::own_shell);
    platform::resume_fallback(&shell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_launch_file_can_only_be_claimed_once() {
        #[cfg(unix)]
        let base = std::env::temp_dir();
        #[cfg(windows)]
        let base = platform::resume_profile().unwrap();
        let dir = base.join(format!("hc-resume-{}", platform::random_hex()));
        platform::private_dir(&dir).unwrap();
        let path = dir.join(format!("resume-1-{}.json", platform::random_hex()));
        let contents = Launch { argv: vec!["example".into()], cwd: String::new(), shell: Vec::new() };
        serde_json::to_writer(platform::private_file(&path).unwrap(), &contents).unwrap();
        assert_eq!(claim(&path).unwrap().argv, contents.argv);
        assert!(claim(&path).is_err());
        std::fs::remove_dir(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn wrappers_change_what_launches_but_never_the_stored_report() {
        let dir = std::env::temp_dir().join(format!("hc-resume-{}", platform::random_hex()));
        platform::private_dir(&dir).unwrap();
        let owner = crate::resume::Identity { pid: 1, start: 1 };
        let argv: Vec<String> = ["claude", "--resume", "42"].map(Into::into).into();
        let record = Record {
            owner,
            ancestors: vec![],
            argv: argv.clone(),
            reported_cwd: None,
            owner_cwd: None,
            gone_since: None,
            session: None,
        };
        let launched = |wrap: &crate::config::ResumeWrap| {
            let (name, ..) = prepare(&dir, 1, &["/bin/sh".into()], "/", &record, wrap).unwrap();
            let launch: Launch = serde_json::from_slice(&std::fs::read(dir.join(name)).unwrap()).unwrap();
            launch.argv
        };
        let config = |text| toml::from_str::<crate::config::Config>(text).unwrap().resume_wrap();
        assert_eq!(launched(&crate::config::ResumeWrap::default()), argv);
        let swapped = config("[resume_executable]\nclaude = ['cswap', 'run', '--']");
        assert_eq!(launched(&swapped), ["cswap", "run", "--", "--resume", "42"]);
        let both = config("resume_prefix = ['kv', '--']\n[resume_executable]\nclaude = ['cswap', 'run', '--']");
        assert_eq!(launched(&both), ["kv", "--", "cswap", "run", "--", "--resume", "42"]);
        assert_eq!(record.argv, argv);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
