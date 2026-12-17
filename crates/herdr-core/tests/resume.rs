#![cfg(unix)]
mod common;

use common::*;
use serde_json::Value;
use std::fs;
use std::io::BufRead;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const REPORTER: &str = r#"
#!/bin/sh
set -eu

encode() { printf '%s' "$1" | base64 | tr -d '\r\n'; }
report() {
    body="pid=$$:time=$(date +%s):$1"
    mac=$(printf '%s:%s' "$body" "$OSC7577_TOKEN" | {
        if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi
    })
    printf '\033]7577;%s:mac=%s\033\\' "$body" "${mac%% *}"
}
arm() {
    name=fixture-resume
    if [ "$1" = missing-exe ]; then name=fixture-missing; fi
    report "argv=$(encode "$name"),$(encode resumed),$(encode "two words"),$(encode "a'\"b"),$(encode '$(echo unexpected)'),:cwd=$(encode "$RESUME_CWD")${SESSION_REPORT:+:session=$(encode "$SESSION_REPORT")}"
}

case "$1" in
    resumed)
        shift
        # A test holds the resumed program back to look at the terminal before it reports again.
        while [ -f "${RESUME_HOLD:-/nonexistent}" ]; do sleep 0.03; done
        if [ -n "${SESSION_REPORT:-}" ]; then SESSION_REPORT=claude:b; fi
        if [ -f "${RESUME_GHOST:-/nonexistent}" ]; then
            # An accepted report from a process that is not in this terminal: no owner is found for it.
            body="pid=999999:time=$(date +%s):argv=$(encode fixture-resume),$(encode resumed)"
            mac=$(printf '%s:%s' "$body" "$OSC7577_TOKEN" | { if command -v sha256sum >/dev/null; then sha256sum; else shasum -a 256; fi; })
            printf '\033]7577;%s:mac=%s\033\\' "$body" "${mac%% *}"
            echo GHOST_SENT
            read -r line || :
            exit 0
        fi
        if [ -r /proc/$$/status ]; then
            while read -r key value; do
                if [ "$key" = SigIgn: ]; then printf '%s\n' "$value" > "$RESUME_PROOF.sigign"; break; fi
            done < /proc/$$/status
        fi
        printf '%s\0' "$(pwd -P)" "$OSC7577_TOKEN" "$@" > "$RESUME_PROOF"
        arm normal
        echo RESUME_REARMED
        read -r line || :
        ;;
    via-hc)
        printf '%s' "$OSC7577_TOKEN" > "$RESUME_INITIAL"
        # What a hook does: report through hc from a child shell whose stdout is a pipe,
        # without a controlling terminal (Claude Code runs hooks detached): hc writes to the
        # owner's. (The owner here is /bin/bash, whose environment macOS hides, so the token
        # stays; reading it from the owner is a unit test in resume/report.rs.)
        perl -MPOSIX -e 'POSIX::setsid() or die "setsid: $!"; exec @ARGV' sh -c '"$HC" resume report ${SESSION_REPORT:+--session "$SESSION_REPORT"} --owner "$OWNER" --cwd "$RESUME_CWD" -- "$@"' sh \
            fixture-resume resumed "two words" "a'\"b" '$(echo unexpected)' '' | cat
        echo REPORT_WRITTEN
        read -r line || :
        ;;
    sessions)
        printf '%s' "$OSC7577_TOKEN" > "$RESUME_INITIAL"
        SESSION_REPORT=claude:a arm normal
        echo REPORT_WRITTEN
        while [ ! -f "$RESUME_TRIGGER" ]; do sleep 0.03; done
        SESSION_REPORT=claude:b arm normal
        while [ ! -f "$RESUME_TRIGGER2" ]; do sleep 0.03; done
        report clear=1
        read -r line || :
        ;;
    *)
        printf '%s' "$OSC7577_TOKEN" > "$RESUME_INITIAL"
        arm "$1"
        if [ "$1" = clear ]; then report clear=1; fi
        echo REPORT_WRITTEN
        if [ "$1" = replay-clear ]; then
            while [ ! -f "$RESUME_TRIGGER" ]; do sleep 0.03; done
            report clear=1
            touch "$RESUME_CLEARED"
        fi
        if [ "$1" = survive ]; then
            exec env -u HC_SCOPE sh -c 'trap "" HUP; touch "$RESUME_TRIGGER"; while [ ! -f "$RESUME_CLEARED" ]; do sleep 0.03; done' </dev/null >/dev/null 2>&1
        fi
        read -r line || :
        ;;
esac
"#;

struct Fixture {
    session: Session,
    reporter: PathBuf,
    cwd: PathBuf,
}

impl Fixture {
    fn new(shell: &Path) -> Self {
        let mut session = Session::new();
        let root = &session.root;
        let bin = root.join("bin");
        let cwd = root.join("saved-cwd");
        let elsewhere = root.join("profile-cwd");
        for dir in [&bin, &cwd, &elsewhere] {
            fs::create_dir(dir).unwrap();
        }
        let reporter = bin.join("fixture-resume");
        fs::write(&reporter, REPORTER.trim_start()).unwrap();
        fs::set_permissions(&reporter, fs::Permissions::from_mode(0o700)).unwrap();
        for (key, value) in [
            ("SHELL", shell.to_path_buf()),
            ("RESUME_CWD", cwd.clone()),
            ("RESUME_PROOF", root.join("resumed")),
            ("RESUME_INITIAL", root.join("initial")),
            ("RESUME_TRIGGER", root.join("trigger")),
            ("RESUME_CLEARED", root.join("cleared")),
            ("RESUME_TRIGGER2", root.join("trigger2")),
            ("RESUME_HOLD", root.join("hold")),
            ("RESUME_GHOST", root.join("ghost")),
            ("ENV", root.join("sh-profile")),
            ("ZDOTDIR", root.clone()),
            ("HC_FOREGROUND_MS", PathBuf::from("30")),
            ("OSC7577_TOKEN", PathBuf::from("inherited-token")),
        ] {
            session.env.push((key.into(), value.to_str().unwrap().into()));
        }

        let profile = format!("export PATH='{}':\"$PATH\"\ncd '{}'\n", bin.display(), elsewhere.display());
        for profile_name in [".bashrc", ".bash_profile", ".zshrc", ".profile", "sh-profile"] {
            fs::write(root.join(profile_name), &profile).unwrap();
        }
        let fish = root.join("config/fish");
        fs::create_dir(&fish).unwrap();
        fs::write(
            fish.join("config.fish"),
            format!("set -gx PATH '{}' $PATH\ncd '{}'\n", bin.display(), elsewhere.display()),
        )
        .unwrap();
        Self { session, reporter, cwd }
    }

    fn start(&self, mode: &str, direct: bool) -> String {
        let s = &self.session;
        s.json(&["server", "start"]);
        let argv = if direct {
            vec![self.reporter.to_str().unwrap(), mode]
        } else {
            vec![
                "/bin/sh",
                "-c",
                "\"$@\"; echo CHILD_FINISHED; exec /bin/sh -i",
                "sh",
                self.reporter.to_str().unwrap(),
                mode,
            ]
        };
        let t = run(s, &[["--keep", "--cwd", s.root.to_str().unwrap(), "--"].as_slice(), &argv].concat());
        wait_until("report reached core", || text(s, &t).contains("REPORT_WRITTEN"));
        t
    }

    fn reg_record(&self, t: &str) -> Value {
        let registry: Value = serde_json::from_slice(&fs::read(self.state().join("terminals.json")).unwrap()).unwrap();
        registry["terminals"][herdr_core::terminals::parse_id(t).unwrap().to_string()].clone()
    }

    fn state(&self) -> PathBuf {
        self.session.root.join("state/herdr-core/test")
    }

    fn has_word(&self, t: &str) -> bool {
        self.reg_record(t)["resume"]["words"].as_object().unwrap().values().any(|w| w["record"].is_object())
    }

    fn holder_loss(&self, t: &str) {
        let s = &self.session;
        let pid = get(s, t)["pid"].as_i64().unwrap();
        let holder = s.json(&["server", "status"])["holder"]["pid"].as_i64().unwrap();
        assert_eq!(unsafe { libc::kill(holder as i32, libc::SIGKILL) }, 0);
        wait_until("replacement terminal process", || get(s, t)["pid"].as_i64().is_some_and(|p| p != pid));
    }

    fn verify_resume(&self, t: &str) {
        let s = &self.session;
        wait_until("resumed program rearmed", || text(s, t).contains("RESUME_REARMED"));
        if cfg!(target_os = "linux") {
            let ignored = fs::read_to_string(s.root.join("resumed.sigign")).unwrap();
            let ignored = u64::from_str_radix(ignored.trim(), 16).unwrap();
            assert_eq!(ignored & (1 << (libc::SIGPIPE - 1)), 0, "the resumed program ignores SIGPIPE");
        }
        let proof = fs::read(s.root.join("resumed")).unwrap();
        let parts: Vec<_> = proof.split(|b| *b == 0).collect();
        let physical_cwd = fs::canonicalize(&self.cwd).unwrap();
        assert_eq!(parts[0], physical_cwd.as_os_str().as_encoded_bytes());
        assert_eq!(parts[1].len(), 32);
        assert_ne!(parts[1], fs::read(s.root.join("initial")).unwrap());
        assert_eq!(&parts[2..], [b"two words".as_slice(), b"a'\"b", b"$(echo unexpected)", b"", b""]);
        assert_eq!(get(s, t)["cwd"], self.cwd.to_str().unwrap());
    }

    fn verify_shell(&self, t: &str) {
        let s = &self.session;
        let mut viewer = framed::Viewer::attach(s, t, 80, 24, serde_json::json!({}));
        s.json(&["send", t, "printf 'SHELL_%s_READY\\n' FIXTURE"]);
        viewer.shows("SHELL_FIXTURE_READY");
    }
}

const WRAPPER: &str = r#"
#!/bin/sh
printf '%s\0' "$(pwd -P)" "$@" > "$WRAP_PROOF"
shift 2
exec fixture-resume "$@"
"#;

impl Fixture {
    /// The reporter runs under bash and reports through hc from a child sh, which must be skipped.
    fn start_via_hc(&mut self) -> Option<String> {
        self.start_via_hc_as(None)
    }

    /// With `link`, the owner runs as that symlink to bash: its executable's name is not the name it was started as.
    fn start_via_hc_as(&mut self, link: Option<&str>) -> Option<String> {
        let name = |path: &str| fs::canonicalize(path).unwrap().file_name().unwrap().to_str().unwrap().to_owned();
        let (owner, child) = (name("/bin/bash"), name("/bin/sh"));
        if owner == child {
            return None; // sh is bash here: nothing tells them apart
        }
        self.session.env.push(("HC".into(), self.session.bin.to_str().unwrap().into()));
        let mut bash = "/bin/bash".to_string();
        let owner = match link {
            Some(link) => {
                let path = self.session.root.join(link);
                std::os::unix::fs::symlink("/bin/bash", &path).unwrap();
                bash = path.to_str().unwrap().into();
                link.to_string()
            }
            None => owner,
        };
        self.session.env.push(("OWNER".into(), owner));
        let s = &self.session;
        s.json(&["server", "start"]);
        let script = "\"$@\"; echo CHILD_FINISHED; exec /bin/sh -i";
        let argv = ["/bin/sh", "-c", script, "sh", &bash, self.reporter.to_str().unwrap(), "via-hc"];
        let t = run(s, &[["--keep", "--cwd", s.root.to_str().unwrap(), "--"].as_slice(), &argv].concat());
        wait_until("report reached core", || text(s, &t).contains("REPORT_WRITTEN"));
        Some(t)
    }
}

#[test]
fn a_report_made_by_hc_from_a_child_shell_resumes_the_program() {
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    let Some(t) = f.start_via_hc() else { return };
    wait_until("saved command", || f.has_word(&t));
    f.holder_loss(&t);
    f.verify_resume(&t);
}

#[test]
fn a_wrapped_resume_runs_the_wrapper_in_the_reported_folder() {
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    let wrapper = f.reporter.with_file_name("wrapper");
    fs::write(&wrapper, WRAPPER.trim_start()).unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let proof = f.session.root.join("wrapped");
    f.session.env.push(("WRAP_PROOF".into(), proof.to_str().unwrap().into()));
    let config = f.session.root.join("config/herdr-core");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "[resume_executable]\nfixture-resume = ['wrapper', 'run', '--']\n").unwrap();
    let t = f.start("normal", false);
    wait_until("saved command", || f.has_word(&t));
    assert!(!proof.exists());
    f.holder_loss(&t);
    f.verify_resume(&t);
    let wrapped = fs::read(&proof).unwrap();
    let parts: Vec<_> = wrapped.split(|b| *b == 0).collect();
    assert_eq!(parts[0], fs::canonicalize(&f.cwd).unwrap().as_os_str().as_encoded_bytes());
    assert_eq!(&parts[1..4], [b"run".as_slice(), b"--", b"resumed"]);
    assert_eq!(f.reg_record(&t)["resume"]["words"].as_object().unwrap().len(), 1, "the report is stored as sent");
}

#[test]
fn stopping_between_spaced_resumes_keeps_the_ones_still_waiting() {
    if !can_resume() {
        return;
    }
    let f = Fixture::new(bash());
    let s = &f.session;
    let config = s.root.join("config/herdr-core");
    fs::create_dir_all(&config).unwrap();
    fs::write(config.join("config.toml"), "resume_spacing = 3600\n").unwrap();
    s.json(&["server", "start"]);
    let ts: Vec<String> = (0..3)
        .map(|_| {
            let t =
                run(s, &["--keep", "--cwd", s.root.to_str().unwrap(), "--", f.reporter.to_str().unwrap(), "normal"]);
            wait_until("saved command", || text(s, &t).contains("REPORT_WRITTEN") && f.has_word(&t));
            t
        })
        .collect();
    s.json(&["server", "stop"]);
    s.json(&["server", "start"]);
    let rearmed = |t: &String| text(s, t).contains("RESUME_REARMED");
    wait_until("the first resume starts at once", || ts.iter().any(rearmed));
    std::thread::sleep(std::time::Duration::from_millis(2500)); // the loop runs every second
    let waiting: Vec<_> = ts.iter().filter(|t| !rearmed(t)).collect();
    assert_eq!(waiting.len(), 2, "the others wait for their turn");
    s.json(&["server", "stop"]);
    for t in &waiting {
        assert!(f.has_word(t), "{t} keeps its resume record");
    }
    fs::write(config.join("config.toml"), "resume_spacing = 0\n").unwrap();
    s.json(&["server", "start"]);
    for t in waiting {
        wait_until("a waiting terminal resumes after the next start", || rearmed(t));
    }
}

fn can_resume() -> bool {
    unsafe { libc::geteuid() != 0 }
}

fn bash() -> &'static Path {
    Path::new("/bin/bash")
}

#[test]
fn a_shared_state_directory_disables_resume_without_changing_its_mode() {
    let f = Fixture::new(bash());
    let s = &f.session;
    let existing = can_resume().then(|| {
        let t = f.start("replay-clear", true);
        wait_until("saved command", || f.has_word(&t));
        t
    });
    let state = f.state();
    fs::create_dir_all(&state).unwrap();
    fs::set_permissions(&state, fs::Permissions::from_mode(0o750)).unwrap();
    s.json(&["server", if existing.is_some() { "restart" } else { "start" }]);
    if existing.is_some() {
        fs::write(s.root.join("trigger"), b"").unwrap();
        wait_until("the existing pane sent a report", || s.root.join("cleared").exists());
    }
    run(s, &["sh", "-c", "printf '%s\\n' \"${OSC7577_TOKEN-unset}\" > \"$HOME/token\""]);
    wait_until("probe records the token", || fs::read(s.root.join("token")).is_ok_and(|bytes| !bytes.is_empty()));
    assert_eq!(fs::read(s.root.join("token")).unwrap(), b"unset\n");
    assert_eq!(fs::metadata(&state).unwrap().permissions().mode() & 0o777, 0o750);
    if let Some(t) = existing {
        assert!(f.reg_record(&t)["resume"].is_null());
    }
    let log = fs::read_to_string(state.join("core.log")).unwrap();
    assert_eq!(log.matches("OSC 7577 resume disabled").count(), 1, "{log}");
}

#[test]
fn a_pane_discards_its_resume_record_when_state_becomes_shared() {
    if !can_resume() {
        return;
    }
    let f = Fixture::new(bash());
    let s = &f.session;
    let t = f.start("replay-clear", true);
    wait_until("saved command", || f.has_word(&t));
    let core = s.json(&["server", "status"])["pid"].clone();
    fs::set_permissions(f.state(), fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(s.root.join("trigger"), b"").unwrap();
    wait_until("the core discarded the pane's resume state", || f.reg_record(&t)["resume"].is_null());
    fs::set_permissions(f.state(), fs::Permissions::from_mode(0o700)).unwrap();
    f.holder_loss(&t);
    f.verify_shell(&t);
    assert!(!s.root.join("resumed").exists());
    assert_eq!(s.json(&["server", "status"])["pid"], core);
}

#[cfg(target_os = "linux")]
#[test]
fn a_surviving_owner_is_not_started_a_second_time() {
    if !can_resume() {
        return;
    }
    let f = Fixture::new(bash());
    let s = &f.session;
    let t = f.start("survive", true);
    wait_until("owner can survive holder loss", || s.root.join("trigger").exists() && f.has_word(&t));
    let owner = get(s, &t)["pid"].as_i64().unwrap();
    f.holder_loss(&t);
    let survived = pid_alive(owner);
    let resumed = s.root.join("resumed").exists();
    fs::write(s.root.join("cleared"), b"").unwrap();
    wait_until("the original owner exits", || !pid_alive(owner));
    assert!(survived);
    assert!(!resumed);
    f.verify_shell(&t);
}

#[test]
fn a_first_process_resume_survives_shutdown_signals_only() {
    if !can_resume() {
        return;
    }
    std::thread::scope(|scope| {
        for signal in [libc::SIGKILL, libc::SIGTERM, libc::SIGHUP] {
            scope.spawn(move || {
                let f = Fixture::new(bash());
                let s = &f.session;
                let t = f.start("normal", true);
                wait_until("saved command", || f.has_word(&t));
                let pid = get(s, &t)["pid"].as_i64().unwrap();
                assert_eq!(unsafe { libc::kill(pid as i32, signal) }, 0);
                wait_until("replacement terminal process", || get(s, &t)["pid"].as_i64().is_some_and(|p| p != pid));
                if signal == libc::SIGKILL {
                    f.verify_shell(&t);
                    assert!(!s.root.join("resumed").exists());
                } else {
                    f.verify_resume(&t);
                }
            });
        }
    });
}

#[test]
fn shell_profiles_supply_path_and_the_helper_restores_cwd_and_exact_arguments() {
    if !can_resume() {
        return;
    }
    let path = std::env::var_os("PATH").expect("PATH");
    std::thread::scope(|scope| {
        for name in ["bash", "zsh", "sh", "dash", "fish"] {
            let Some(shell) = std::env::split_paths(&path).map(|dir| dir.join(name)).find(|exe| exe.is_file()) else {
                continue;
            };
            scope.spawn(move || {
                let f = Fixture::new(&shell);
                let t = f.start("normal", false);
                wait_until("saved command", || f.has_word(&t));
                f.holder_loss(&t);
                f.verify_resume(&t);
                f.session.json(&["keys", &t, "enter"]);
                f.verify_shell(&t);
            });
        }
    });
}

#[test]
fn restart_preserves_the_program_and_stop_restores_a_first_process() {
    if !can_resume() {
        return;
    }
    let f = Fixture::new(bash());
    let s = &f.session;
    let t = f.start("normal", true);
    wait_until("saved command", || f.has_word(&t));
    let initial = fs::read_to_string(s.root.join("initial")).unwrap();
    assert_ne!(initial, "inherited-token");
    let pid = get(s, &t)["pid"].clone();
    s.json(&["server", "restart"]);
    assert_eq!(get(s, &t)["pid"], pid);
    assert_eq!(f.reg_record(&t)["resume"]["token"], initial);
    let exec = s.hc(&["exec", "--", "sh", "-c", "printf '%s' \"${OSC7577_TOKEN-unset}\""]);
    assert!(exec.status.success());
    assert_eq!(exec.stdout, b"unset");
    s.json(&["server", "stop"]);
    s.json(&["server", "start"]);
    f.verify_resume(&t);
    s.json(&["keys", &t, "enter"]);
    wait_until("direct program's ordinary exit ends the terminal", || get(s, &t)["state"] == "finished");
}

#[test]
fn explicit_clear_and_unseen_clear_on_adoption_remove_the_resume_command() {
    if !can_resume() {
        return;
    }
    for mode in ["clear", "replay-clear"] {
        let f = Fixture::new(bash());
        let s = &f.session;
        let t = f.start(mode, false);
        if mode == "replay-clear" {
            wait_until("saved command", || f.has_word(&t));
            let core = s.json(&["server", "status"])["pid"].as_i64().unwrap();
            assert_eq!(unsafe { libc::kill(core as i32, libc::SIGKILL) }, 0);
            wait_until("core gone", || !s.connect_ok());
            fs::write(s.root.join("trigger"), b"").unwrap();
            wait_until("clear written while core is down", || s.root.join("cleared").exists());
        }
        f.holder_loss(&t);
        f.verify_shell(&t);
        assert!(!s.root.join("resumed").exists());
    }
}

#[test]
fn owner_exit_grace_and_rapid_resume_loss() {
    if !can_resume() {
        return;
    }
    let f = Fixture::new(bash());
    let s = &f.session;
    let t = f.start("normal", false);
    wait_until("saved command", || f.has_word(&t));
    s.json(&["keys", &t, "enter"]);
    wait_until("owner exited", || text(s, &t).contains("CHILD_FINISHED"));
    f.holder_loss(&t);
    f.verify_resume(&t);
    wait_until("resumed program has reported again", || f.has_word(&t));
    fs::remove_file(s.root.join("resumed")).unwrap();
    f.holder_loss(&t);
    f.verify_shell(&t);
    assert!(!s.root.join("resumed").exists());
}

#[test]
fn long_gone_owner_missing_cwd_missing_executable_and_kill() {
    if !can_resume() {
        return;
    }
    std::thread::scope(|scope| {
        for mode in ["long-gone", "missing-cwd", "missing-exe", "kill"] {
            scope.spawn(move || {
                let f = Fixture::new(bash());
                let s = &f.session;
                let t = f.start(mode, false);
                wait_until("saved command", || f.has_word(&t));
                match mode {
                    "long-gone" => {
                        s.json(&["keys", &t, "enter"]);
                        wait_until("owner's grace expires", || !f.has_word(&t));
                    }
                    "missing-cwd" => fs::remove_dir(&f.cwd).unwrap(),
                    "kill" => {
                        assert_eq!(s.json(&["kill", &t])["reason"], "killed");
                        assert!(f.reg_record(&t)["resume"].is_null());
                        return;
                    }
                    _ => {}
                }
                f.holder_loss(&t);
                f.verify_shell(&t);
                assert!(!s.root.join("resumed").exists());
            });
        }
    });
}

fn quiet_run(s: &Session, token: bool, args: &[&str]) -> std::process::Output {
    use std::os::unix::process::CommandExt;
    let mut cmd = s.cmd();
    cmd.args(args).stdin(std::process::Stdio::null());
    if token {
        cmd.env("OSC7577_TOKEN", "token");
    }
    // No controlling terminal, so a test never writes into the terminal that runs it.
    unsafe { cmd.pre_exec(|| (libc::setsid() >= 0).then_some(()).ok_or_else(std::io::Error::last_os_error)) };
    cmd.output().unwrap()
}

#[test]
fn resume_reports_do_nothing_outside_a_kept_terminal_and_refuse_bad_commands() {
    use std::os::unix::process::CommandExt;
    let s = Session::new();
    // An owner without a terminal either, so neither can be written to.
    let mut owner = std::process::Command::new("sleep");
    owner.arg("60").env_remove("OSC7577_TOKEN").stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null());
    unsafe { owner.pre_exec(|| (libc::setsid() >= 0).then_some(()).ok_or_else(std::io::Error::last_os_error)) };
    let mut owner = owner.spawn().unwrap();
    let pid = owner.id().to_string();
    for (token, why) in
        [(false, "OSC7577_TOKEN is not set"), (true, "neither this command nor the owner has a terminal")]
    {
        let verbose: [&[&str]; 2] = [
            &["resume", "report", "--pid", &pid, "--verbose", "--", "x"],
            &["resume", "clear", "--pid", &pid, "--verbose"],
        ];
        for args in verbose {
            let out = quiet_run(&s, token, args);
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
            assert!(out.stdout.is_empty());
            assert!(String::from_utf8_lossy(&out.stderr).contains(why), "{}", String::from_utf8_lossy(&out.stderr));
        }
        let out = quiet_run(&s, token, &["resume", "report", "--pid", &pid, "--", "x"]);
        assert!(out.status.success() && out.stdout.is_empty() && out.stderr.is_empty());
    }
    let out = quiet_run(&s, true, &["resume", "report", "--owner", "nobody", "--", "x"]);
    assert!(!out.status.success() && String::from_utf8_lossy(&out.stderr).contains("no ancestor named nobody"));
    let _ = owner.kill();
    let _ = owner.wait();
    for args in [
        vec!["resume", "report"],
        vec!["resume", "report", "--", "-x"],
        vec!["resume", "report", "--", "./x"],
        vec!["resume", "report", "--cwd", "rel", "--", "x"],
        vec!["resume", "report", "--session", "claude", "--", "claude", "--resume", "abc"],
        vec!["resume", "report", "--session", ":abc", "--", "x"],
        vec!["resume", "report", "--session", "claude:", "--", "x"],
    ] {
        let out = quiet_run(&s, false, &args);
        assert!(!out.status.success(), "{args:?}");
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
        if args.contains(&"--session") {
            assert!(String::from_utf8_lossy(&out.stderr).contains("<agent>:<id>"), "{args:?}");
        }
    }
    let many: Vec<_> = ["resume", "report", "--"].into_iter().chain(std::iter::repeat_n("a", 65)).collect();
    assert!(!quiet_run(&s, false, &many).status.success());
}

fn session_of(s: &Session, t: &str) -> Value {
    get(s, t).get("session").cloned().unwrap_or(Value::Null)
}

#[test]
fn a_reported_session_is_public_follows_newer_reports_and_goes_with_a_clear() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let f = Fixture::new(bash());
    let s = &f.session;
    let t = f.start("sessions", false);
    wait_until("first session", || session_of(s, &t) == json!({"agent": "claude", "id": "a"}));
    let plain = run(s, &["sh", "-c", "sleep 100"]);
    assert!(get(s, &plain).get("session").is_none(), "a terminal that never reported has none");

    let mut conn = s.connect();
    conn.call(1, "events.subscribe", json!({"terminal": t}));
    let mut next = |data: Value| {
        let event = next_event(&mut conn, |m| m["params"]["type"] == "session");
        assert_eq!(event["params"]["terminal"], t.as_str());
        assert_eq!(event["params"]["data"], data);
    };
    fs::write(s.root.join("trigger"), b"").unwrap();
    next(json!({"session": {"agent": "claude", "id": "b"}}));
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "b"}));
    fs::write(s.root.join("trigger2"), b"").unwrap();
    next(json!({"session": null}));
    assert!(get(s, &t).get("session").is_none(), "hc resume clear removes it");
    let _ = s.hc(&["kill", &plain]);
}

#[test]
fn the_session_is_public_but_never_its_command_or_token() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:abc".into()));
    let Some(t) = f.start_via_hc() else { return };
    let s = &f.session;
    wait_until("session from hc resume report --session", || {
        session_of(s, &t) == json!({"agent": "claude", "id": "abc"})
    });
    let token = f.reg_record(&t)["resume"]["token"].as_str().unwrap().to_owned();
    for out in [s.hc(&["get", &t]), s.hc(&["ls"])] {
        let out = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.contains("abc"), "{out}");
        assert!(!out.contains(&token) && !out.contains("unexpected") && !out.contains("two words"), "{out}");
    }
}

#[test]
fn a_recovered_terminal_keeps_its_session_until_the_resumed_program_reports() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:a".into()));
    let s = &f.session;
    let t = f.start("normal", false);
    wait_until("saved command", || f.has_word(&t));
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "a"}));
    fs::write(s.root.join("hold"), b"").unwrap();
    f.holder_loss(&t);
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "a"}), "right after recovery");
    assert_eq!(f.reg_record(&t)["session"], json!({"agent": "claude", "id": "a"}), "and saved");
    s.json(&["server", "restart"]);
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "a"}), "also after a core restart");
    fs::remove_file(s.root.join("hold")).unwrap();
    wait_until("the resumed program reports", || session_of(s, &t) == json!({"agent": "claude", "id": "b"}));
}

#[test]
fn a_terminal_that_falls_back_to_a_shell_has_no_session() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:a".into()));
    let s = &f.session;
    let t = f.start("normal", false);
    wait_until("saved command", || f.has_word(&t));
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "a"}));
    fs::remove_dir(&f.cwd).unwrap();
    f.holder_loss(&t);
    f.verify_shell(&t);
    assert!(get(s, &t).get("session").is_none());
}

#[test]
fn a_resume_the_helper_cannot_start_clears_the_session_once() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:a".into()));
    let s = &f.session;
    let t = f.start("missing-exe", false);
    wait_until("saved command", || f.has_word(&t));
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "a"}));
    let mut conn = s.connect();
    conn.call(1, "events.subscribe", json!({"terminal": t}));
    f.holder_loss(&t);
    let event = next_event(&mut conn, |m| m["params"]["type"] == "session");
    assert_eq!(event["params"]["data"], json!({"session": null}));
    f.verify_shell(&t);
    assert!(get(s, &t).get("session").is_none());
    conn.reader.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(1500))).unwrap();
    let mut line = String::new();
    while conn.reader.read_line(&mut line).is_ok_and(|n| n > 0) {
        assert!(!line.contains("\"session\""), "one session event only: {line}");
        line.clear();
    }
}

#[test]
fn a_report_that_finds_no_owner_does_not_take_a_kept_session_away() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:a".into()));
    let s = &f.session;
    let t = f.start("normal", false);
    wait_until("saved command", || f.has_word(&t));
    fs::write(s.root.join("ghost"), b"").unwrap();
    f.holder_loss(&t);
    wait_until("the ownerless report was sent", || text(s, &t).contains("GHOST_SENT"));
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(session_of(s, &t), json!({"agent": "claude", "id": "a"}));
}

#[test]
fn the_session_ends_with_its_program_after_the_exit_grace() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:a".into()));
    let s = &f.session;
    let t = f.start("normal", false);
    wait_until("session", || session_of(s, &t) == json!({"agent": "claude", "id": "a"}));
    s.json(&["keys", &t, "enter"]);
    wait_until("the shell stays, the session goes", || get(s, &t).get("session").is_none());
    assert_eq!(get(s, &t)["state"], "live");
}

#[test]
fn the_owner_may_be_named_by_the_symlink_it_was_started_through() {
    use serde_json::json;
    if !can_resume() {
        return;
    }
    let mut f = Fixture::new(bash());
    f.session.env.push(("SESSION_REPORT".into(), "claude:abc".into()));
    let Some(t) = f.start_via_hc_as(Some("claude-link")) else { return };
    let s = &f.session;
    wait_until("report from an owner found by its argv[0]", || {
        session_of(s, &t) == json!({"agent": "claude", "id": "abc"})
    });
}
