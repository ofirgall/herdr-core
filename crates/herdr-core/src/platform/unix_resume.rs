use super::{ProcessState, ResumeProcess};
use crate::resume::Identity;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::Path;

pub(crate) fn resume_user() -> Option<String> {
    let uid = unsafe { libc::geteuid() };
    (uid != 0 && uid == unsafe { libc::getuid() }).then(|| uid.to_string())
}

pub(crate) fn secure_state_dir(path: &Path) -> io::Result<()> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "state directory must belong to this user"));
    }
    if meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "state directory must be private"));
    }
    Ok(())
}

pub(crate) fn private_launch_file(meta: &std::fs::Metadata) -> bool {
    meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0 && meta.nlink() == 1
}

#[cfg(target_os = "linux")]
pub(crate) fn resume_process(pid: u32) -> ProcessState {
    fn observe(pid: u32) -> io::Result<Option<ResumeProcess>> {
        use std::os::fd::AsRawFd;
        let process = std::fs::File::open(format!("/proc/{pid}"))?;
        let dir = std::path::PathBuf::from(format!("/proc/self/fd/{}", process.as_raw_fd()));
        let stat = std::fs::read(dir.join("stat"))?;
        let Some(at) = stat.iter().rposition(|b| *b == b')') else { return Ok(None) };
        let fields = std::str::from_utf8(&stat[at + 1..]).map_err(io::Error::other)?;
        let mut fields = fields.split_ascii_whitespace();
        if matches!(fields.next(), Some("Z" | "X")) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let Some(parent) = fields.next().and_then(|s| s.parse().ok()) else { return Ok(None) };
        let Some(start) = fields.nth(17).and_then(|s| s.parse().ok()) else { return Ok(None) };
        let status = std::fs::read(dir.join("status"))?;
        let user = status
            .split(|b| *b == b'\n')
            .find_map(|l| l.strip_prefix(b"Uid:"))
            .and_then(|s| std::str::from_utf8(s).ok())
            .and_then(|s| s.split_ascii_whitespace().nth(1));
        let Some(user) = user else { return Ok(None) };
        Ok(Some(ResumeProcess { identity: Identity { pid, start }, parent, user: user.into() }))
    }
    match observe(pid) {
        Ok(Some(process)) => ProcessState::Alive(process),
        Err(e) if matches!(e.kind(), io::ErrorKind::NotFound) || e.raw_os_error() == Some(libc::ESRCH) => {
            // hidepid can make a live process invisible, in which case kill(0) sees it or returns EPERM.
            if std::path::Path::new(&format!("/proc/{pid}")).exists()
                || (pid <= i32::MAX as u32
                    && unsafe { libc::kill(pid as i32, 0) } != 0
                    && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            {
                ProcessState::Gone
            } else {
                ProcessState::Unknown
            }
        }
        _ => ProcessState::Unknown,
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn resume_process(pid: u32) -> ProcessState {
    let Ok(raw_pid) = i32::try_from(pid) else { return ProcessState::Unknown };
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let len = unsafe { libc::proc_pidinfo(raw_pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if len != size {
        return if io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH) {
            ProcessState::Gone
        } else {
            ProcessState::Unknown
        };
    }
    if info.pbi_status == 5 {
        return ProcessState::Gone; // SZOMB
    }
    let mut usage: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    if unsafe { libc::proc_pid_rusage(raw_pid, libc::RUSAGE_INFO_V0, (&raw mut usage).cast()) } != 0 {
        return ProcessState::Unknown;
    }
    ProcessState::Alive(ResumeProcess {
        identity: Identity { pid, start: usage.ri_proc_start_abstime },
        parent: info.pbi_ppid,
        user: info.pbi_uid.to_string(),
    })
}

/// The name of a process's executable (its file name), if it can be read.
#[cfg(target_os = "linux")]
pub(crate) fn process_exe_name(pid: u32) -> Option<String> {
    let exe = std::fs::read_link(format!("/proc/{pid}/exe")).ok();
    let name =
        exe.as_deref().and_then(Path::file_name).and_then(|n| n.to_str()).map(|n| n.trim_end_matches(" (deleted)"));
    let comm = || std::fs::read_to_string(format!("/proc/{pid}/comm")).ok();
    name.map(str::to_owned).or_else(|| comm().map(|c| c.trim_end().to_owned())).filter(|n| !n.is_empty())
}

#[cfg(target_os = "macos")]
pub(crate) fn process_exe_name(pid: u32) -> Option<String> {
    let mut buf = [0u8; 4096];
    let len = unsafe { libc::proc_pidpath(i32::try_from(pid).ok()?, buf.as_mut_ptr().cast(), buf.len() as u32) };
    let path = Path::new(std::ffi::OsStr::from_bytes(buf.get(..usize::try_from(len).ok()?)?));
    path.file_name()?.to_str().map(str::to_owned)
}

/// The name a process was started as (`comm`), which differs from its executable's
/// file name when it was started through a symlink, e.g. `claude` → `versions/2.1.x`.
#[cfg(target_os = "linux")]
pub(crate) fn process_launch_name(pid: u32) -> Option<String> {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(comm.trim_end().to_owned()).filter(|n| !n.is_empty())
}

#[cfg(target_os = "macos")]
pub(crate) fn process_launch_name(_pid: u32) -> Option<String> {
    None
}

/// The file name of the program as it was invoked (argv[0], `.exe` dropped): `claude` for a symlink
/// `~/.local/bin/claude` whose target is `versions/2.1.352`, which is the executable's own name.
pub(crate) fn process_argv0_name(pid: u32) -> Option<String> {
    let argv0 = process_argv0(pid)?;
    let name = argv0.rsplit('/').next().unwrap_or(&argv0);
    Some(name.strip_suffix(".exe").unwrap_or(name).to_owned()).filter(|n| !n.is_empty())
}

#[cfg(target_os = "linux")]
fn process_argv0(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    String::from_utf8(cmdline.split(|b| *b == 0).next()?.to_vec()).ok()
}

#[cfg(target_os = "macos")]
fn process_argv0(pid: u32) -> Option<String> {
    let mut size = 0usize;
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, i32::try_from(pid).ok()?];
    let mut call = |buf: *mut libc::c_void, size: &mut usize| unsafe {
        libc::sysctl(mib.as_mut_ptr(), 3, buf, size, std::ptr::null_mut(), 0)
    };
    if call(std::ptr::null_mut(), &mut size) != 0 || size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if call(buf.as_mut_ptr().cast(), &mut size) != 0 {
        return None;
    }
    // argc (i32), the executable's path, NUL padding, then argv[0].
    let rest = buf.get(4..size)?;
    let rest = &rest[rest.iter().position(|b| *b == 0)?..];
    let rest = &rest[rest.iter().position(|b| *b != 0)?..];
    String::from_utf8(rest[..rest.iter().position(|b| *b == 0)?].to_vec()).ok()
}

/// One variable of another process's environment (same user only), as it started.
#[cfg(target_os = "linux")]
pub(crate) fn process_env(pid: u32, name: &str) -> Option<String> {
    env_var(&std::fs::read(format!("/proc/{pid}/environ")).ok()?, name)
}

#[cfg(target_os = "macos")]
pub(crate) fn process_env(pid: u32, name: &str) -> Option<String> {
    // KERN_PROCARGS2: argc, the executable path, padding NULs, argc arguments, then the environment.
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, i32::try_from(pid).ok()?];
    let mut size = 0;
    let none = std::ptr::null_mut();
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, none, &mut size, none, 0) } != 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    if unsafe { libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut size, none, 0) } != 0 {
        return None;
    }
    buf.truncate(size);
    let argc = usize::try_from(i32::from_ne_bytes(buf.get(..4)?.try_into().ok()?)).ok()?;
    let mut rest = &buf[4..];
    let skip = |rest: &mut &[u8]| {
        let end = rest.iter().position(|b| *b == 0).unwrap_or(rest.len());
        *rest = &rest[end..];
        let pad = rest.iter().take_while(|b| **b == 0).count();
        *rest = &rest[pad..];
    };
    skip(&mut rest);
    for _ in 0..argc {
        let end = rest.iter().position(|b| *b == 0)?;
        rest = &rest[end + 1..];
    }
    env_var(rest, name)
}

fn env_var(block: &[u8], name: &str) -> Option<String> {
    let prefix = [name.as_bytes(), b"="].concat();
    block
        .split(|b| *b == 0)
        .take_while(|entry| !entry.is_empty())
        .find_map(|entry| entry.strip_prefix(prefix.as_slice()))
        .and_then(|value| String::from_utf8(value.to_vec()).ok())
}

/// The terminal a report goes to, which no pipe can intercept: this process's own, or,
/// when it has none (Claude Code runs hooks without one), the owner's.
pub(crate) fn report_terminal(owner: u32) -> io::Result<std::fs::File> {
    let open = |path: &Path| std::fs::OpenOptions::new().write(true).open(path);
    open(Path::new("/dev/tty")).or_else(|e| process_tty(owner).ok_or(e).and_then(|tty| open(&tty)))
}

#[cfg(target_os = "linux")]
fn process_tty(pid: u32) -> Option<std::path::PathBuf> {
    (0..3)
        .filter_map(|fd| std::fs::read_link(format!("/proc/{pid}/fd/{fd}")).ok())
        .find(|path| path.starts_with("/dev/pts/"))
}

#[cfg(target_os = "macos")]
fn process_tty(pid: u32) -> Option<std::path::PathBuf> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as i32;
    let len = unsafe {
        libc::proc_pidinfo(i32::try_from(pid).ok()?, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
    };
    // NODEV (-1): no controlling terminal.
    if len != size || info.e_tdev == u32::MAX {
        return None;
    }
    let name = unsafe { libc::devname(info.e_tdev as libc::dev_t, libc::S_IFCHR) };
    if name.is_null() {
        return None;
    }
    let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_str().ok()?;
    name.starts_with("tty").then(|| Path::new("/dev").join(name))
}

pub(crate) fn resume_shell(shell: &[String], helper: &Path, file: &Path, first: bool) -> Option<Vec<String>> {
    let exe = shell.first()?;
    let name = Path::new(exe).file_name()?.to_str()?;
    let helper = helper.to_str()?.to_owned();
    let file = file.to_str()?.to_owned();
    if !matches!(name, "bash" | "zsh" | "sh" | "dash" | "fish") {
        let script =
            if first { "exec \"$1\" __resume \"$2\" --first" } else { "\"$1\" __resume \"$2\"; shift 2; exec \"$@\"" };
        let mut words = vec!["/bin/sh".into(), "-c".into(), script.into(), "sh".into(), helper, file];
        if !first {
            words.extend_from_slice(shell);
        }
        return Some(words);
    }
    if !shell[1..].iter().all(|s| matches!(s.as_str(), "-l" | "-i" | "-li" | "-il" | "--login")) {
        return None;
    }
    let login =
        cfg!(target_os = "macos") || shell[1..].iter().any(|s| matches!(s.as_str(), "-l" | "-li" | "-il" | "--login"));
    let (startup, interactive) = if login { ("-lic", "-li") } else { ("-ic", "-i") };
    Some(if name == "fish" {
        let script = if first {
            "exec \"$argv[1]\" __resume \"$argv[2]\" --first".into()
        } else {
            format!("\"$argv[1]\" __resume \"$argv[2]\"; exec \"$argv[3]\" {interactive}")
        };
        vec![exe.clone(), startup.into(), script, helper, file, exe.clone()]
    } else {
        let script = if first {
            "exec \"$1\" __resume \"$2\" --first".into()
        } else {
            format!("\"$1\" __resume \"$2\"; exec \"$0\" {interactive}")
        };
        vec![exe.clone(), startup.into(), script, exe.clone(), helper, file]
    })
}

pub(crate) fn run_resume(argv: &[String], cwd: &str) -> io::Result<i32> {
    fn executable(path: &Path) -> Option<CString> {
        if !path.is_file() {
            return None;
        }
        let path = CString::new(path.as_os_str().as_bytes()).ok()?;
        (unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) } == 0).then_some(path)
    }
    let name = Path::new(&argv[0]);
    let path = if name.is_absolute() {
        executable(name)
    } else {
        std::env::var_os("PATH")
            .and_then(|path| std::env::split_paths(&path).find_map(|dir| executable(&dir.join(name))))
    }
    .ok_or(io::ErrorKind::NotFound)?;
    let args = argv.iter().map(|arg| CString::new(arg.as_bytes())).collect::<Result<Vec<_>, _>>()?;
    let pointers = args.iter().map(|arg| arg.as_ptr()).chain(std::iter::once(std::ptr::null())).collect::<Vec<_>>();
    // The helper runs before the CLI starts any threads.
    unsafe {
        std::env::set_var("PWD", cwd);
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        libc::execv(path.as_ptr(), pointers.as_ptr());
    }
    Err(io::Error::last_os_error())
}

pub(crate) fn resume_shutdown_signal(signal: i32) -> bool {
    matches!(signal, libc::SIGTERM | libc::SIGHUP)
}

pub(crate) fn resume_fallback(shell: &[String]) -> i32 {
    if let Some((exe, args)) = shell.split_first() {
        let _ = std::process::Command::new(exe).args(args).exec();
    }
    1
}
