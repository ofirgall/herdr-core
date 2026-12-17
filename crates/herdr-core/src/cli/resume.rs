//! `hc resume report|clear`: tell core how to start this program again after the terminal is lost.

use super::*;
use crate::resume::{Action, TOKEN};
use std::io::Write;

#[derive(clap::Args)]
pub(super) struct Who {
    /// Name the nearest ancestor with this executable name (repeat for alternatives, e.g. claude and node).
    #[arg(long, value_name = "NAME", conflicts_with = "pid")]
    owner: Vec<String>,
    /// Name this process (default: this command's parent).
    #[arg(long)]
    pid: Option<u32>,
    /// Say on stderr why nothing was sent.
    #[arg(long)]
    verbose: bool,
}

#[derive(Subcommand)]
pub(super) enum ResumeCmd {
    /// Run a command again if this program's terminal is lost: hc resume report -- claude --resume 42.
    ///
    /// Writes a signed report to the terminal (never to stdout). Outside a kept
    /// terminal it does nothing and exits 0.
    Report {
        #[command(flatten)]
        who: Who,
        /// The folder to run it in (absolute; default: the program's own folder).
        #[arg(long)]
        cwd: Option<String>,
        /// The conversation this runs, as <agent>:<id> (claude:abc). Without it core reads it from
        /// known resume commands (claude --resume, codex resume, pi --session).
        #[arg(long, value_name = "AGENT:ID")]
        session: Option<crate::resume::Session>,
        /// The command: a plain name or absolute path, then its arguments.
        #[arg(last = true)]
        argv: Vec<String>,
    },
    /// Forget the resume command: after loss this terminal comes back as a shell.
    Clear {
        #[command(flatten)]
        who: Who,
    },
}

pub(super) fn run(cmd: ResumeCmd) -> Result<(), RpcError> {
    let usage = |message: String| RpcError::new("usage", message, "see `hc resume --help`");
    let (who, action) = match cmd {
        ResumeCmd::Report { who, cwd, session, argv } => (who, Action::Set { argv, cwd, session }),
        ResumeCmd::Clear { who } => (who, Action::Clear),
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    // Checked even outside a kept terminal: a wrong command is a bug in the caller.
    crate::resume::report_frame("", 1, now, &action).map_err(usage)?;
    let quiet = |why: &str| {
        if who.verbose {
            eprintln!("hc: nothing sent: {why}");
        }
        Ok(())
    };
    let own = std::env::var(TOKEN).ok().filter(|t| !t.is_empty());
    let pid = match crate::resume::report_owner(who.pid, &who.owner, std::process::id()) {
        Ok(pid) => pid,
        Err(e) if own.is_some() => return Err(usage(e)),
        Err(_) => return quiet("OSC7577_TOKEN is not set (not in a kept terminal)"),
    };
    // Some agents (Codex) run hooks with a cleaned environment; the owner still has the token.
    let Some(token) = own.or_else(|| crate::platform::process_env(pid, TOKEN)).filter(|t| !t.is_empty()) else {
        return quiet("OSC7577_TOKEN is not set here or in the owner (not in a kept terminal)");
    };
    let Ok(mut terminal) = crate::platform::report_terminal(pid) else {
        return quiet("neither this command nor the owner has a terminal");
    };
    let frame = crate::resume::report_frame(&token, pid, now, &action).map_err(usage)?;
    terminal.write_all(&frame).map_err(|e| RpcError::internal(format!("cannot write to the terminal: {e}")))
}
