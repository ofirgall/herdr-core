//! Lost kept terminals stay live without a holder until recovery starts.
use crate::holder_proto as proto;
use crate::runtime::{Core, now_ms};
use crate::terminals::{KEEP_RETRY_MS, Terminal};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

impl Terminal {
    pub(crate) fn schedule_restart(&mut self, now: u64) {
        let stable = self.program_started_ms.is_some_and(|at| now.saturating_sub(at) >= 10_000);
        self.restart_delay_ms = if stable {
            KEEP_RETRY_MS
        } else {
            match self.restart_delay_ms {
                0 => KEEP_RETRY_MS,
                KEEP_RETRY_MS => 3000,
                3000 => 6000,
                6000 => 12_000,
                12_000 => 30_000,
                _ => 60_000,
            }
        };
        self.restart_after_ms = now + self.restart_delay_ms;
        self.program_started_ms = None;
    }
}

/// Under what the lost program left on screen, so it isn't taken for something still running.
const RESTORED: &[u8] = b"\x1b[0m\r\n\x1b[2m-- the program above ended; this is a new shell --\x1b[0m\r\n";
const RESUMING: &[u8] = b"\x1b[0m\r\n\x1b[2m-- the program above ended; starting it again --\x1b[0m\r\n";

impl Core {
    pub(crate) fn spawn_failed(&self, st: &mut crate::runtime::State, id: u32) {
        let t = st.reg.terminals.get_mut(&id).expect("failed spawn");
        if let Some(resume) = t.resume.take() {
            crate::resume::remove_launch(&self.paths.state, resume.launch.as_deref());
        }
        t.holder = None;
        t.pid = None;
        if st.killing.contains(&id) || !t.keep || t.reason.as_deref().is_none_or(|r| r == "spawn_pending") {
            let reason = t.reason.clone().filter(|r| r != "spawn_pending").unwrap_or_else(|| "holder_lost".into());
            self.record_finish(st, id, proto::Exit { code: None, signal: None }, &reason);
        } else {
            t.schedule_restart(now_ms());
        }
        self.save(st);
        self.changed.notify_waiters();
    }

    /// Respawns lost kept terminals. Returns when to call again for resumes still waiting their turn.
    pub(crate) async fn recover_kept(self: Arc<Self>, startup: bool) -> Option<Duration> {
        let pending = self.lock().reg.terminals.values().any(|t| t.is_live() && t.keep && t.holder.is_none());
        if !pending || crate::platform::host_shutdown_in_progress() {
            return None;
        }
        if self.sweeps.load(Ordering::SeqCst) != 0 || self.lock().stopping || self.restart.load(Ordering::SeqCst) {
            return None;
        }
        if let Err(e) = self.ensure_holder().await {
            let _ = writeln!(io::stderr(), "core: kept terminals waiting for a holder: {e}");
            return None;
        }
        let settings = crate::config::load(&self.paths.config).and_then(|settings| {
            let shell = settings.shell()?;
            Ok((shell, settings.restore_screen.unwrap_or(false), settings.resume_wrap(), settings.resume_spacing()))
        });
        let (shell, restore_screen, wrap, spacing) = match settings {
            Ok(settings) => settings,
            Err(e) => {
                let _ = writeln!(io::stderr(), "core: kept terminals waiting for a shell: {}", e.message);
                return None;
            }
        };
        let base_env = crate::platform::program_env().await;
        let mut st = self.lock();
        if st.stopping
            || self.restart.load(Ordering::SeqCst)
            || self.sweeps.load(Ordering::SeqCst) != 0
            || crate::platform::host_shutdown_in_progress()
        {
            return None;
        }
        let now = now_ms();
        let ids: Vec<u32> = st
            .reg
            .terminals
            .values()
            .filter(|t| t.is_live() && t.keep && t.holder.is_none() && (startup || t.restart_after_ms <= now))
            .map(|t| t.id())
            .collect();
        // Plain shells start at once. Resumes start one `spacing` after another, after any already waiting.
        // A waiting terminal keeps its resume record, so a stop or shutdown meanwhile loses nothing.
        let waiting = st.reg.terminals.values().filter(|t| t.holder.is_none()).map(|t| t.resume_at_ms).max();
        let first = waiting.filter(|at| *at > 0).map_or(now, |at| (at + spacing.as_millis() as u64).max(now));
        let wants_slot = |t: &crate::terminals::Terminal| {
            t.resume_at_ms == 0 && t.resume.as_ref().is_some_and(crate::resume::Resume::would_resume)
        };
        let new = ids.iter().map(|id| wants_slot(&st.reg.terminals[id]));
        let slots = slots(new, first, spacing.as_millis() as u64);
        for (id, slot) in ids.iter().zip(slots) {
            if let Some(at) = slot {
                st.reg.terminals.get_mut(id).expect("pending").resume_at_ms = at;
            }
        }
        let mut wait: Option<u64> = None;
        let mut cleared = Vec::new();
        for id in ids {
            let Some(holder) = st.current() else { break };
            let instance = holder.instance.clone();
            let t = st.reg.terminals.get_mut(&id).expect("pending");
            if t.resume_at_ms > now {
                wait = Some(wait.map_or(t.resume_at_ms - now, |w| w.min(t.resume_at_ms - now)));
                continue;
            }
            t.resume_at_ms = 0;
            let env = crate::api::child_env(base_env.clone(), t.restart_env.clone());
            t.identity = crate::api::terminal_identity(&env);
            let cwd = t
                .last_cwd
                .as_ref()
                .filter(|p| std::path::Path::new(p).is_dir())
                .or_else(|| std::path::Path::new(&t.cwd).is_dir().then_some(&t.cwd))
                .cloned()
                .unwrap_or_else(|| {
                    env.get("HOME").or_else(|| env.get("USERPROFILE")).cloned().unwrap_or_else(|| "/".into())
                });
            let mut resume = crate::resume::Resume::new(&self.paths.state);
            let attempt = t
                .resume
                .take()
                .filter(|_| resume.is_some())
                .and_then(|old| old.prepare(&self.paths.state, id, &shell, &cwd, &wrap));
            let (launch, argv, cwd) = match attempt {
                Some((file, argv, cwd)) => (Some(file), argv, cwd),
                None => (None, shell.clone(), cwd),
            };
            let resuming = launch.is_some();
            // A resumed program keeps its session until it reports; a plain shell runs none.
            if !resuming && t.session.is_some() {
                cleared.push(t.clone());
                t.session = None;
            }
            let (env, scope) = crate::api::terminal_env(&self, id, &cwd, env, resume.as_ref());
            if let Some(resume) = &mut resume {
                resume.rearmed = resuming;
                resume.launch = launch;
            }
            t.resume = resume;
            t.scope = Some(scope);
            t.holder = Some(instance);
            t.argv = shell.clone();
            t.cwd = cwd.clone();
            t.template = None;
            t.reported = false;
            if !resuming {
                t.afar.clear();
            }
            t.title.clear();
            t.full_screen = false;
            t.win32_input = false;
            t.printed = 0;
            t.screen = "exact".into();
            t.submit = None;
            t.stop = None;
            t.paste_gap_ms = None;
            let spawn = proto::Spawn { argv, env, cwd, cols: t.cols, rows: t.rows };
            let identity = t.identity.clone();
            if !restore_screen {
                let _ = std::fs::remove_file(self.snapshot_path(id));
            }
            // A retry after a failed spawn keeps the screen the first try built.
            let mut screen = st.screens.remove(&id).filter(|_| restore_screen).unwrap_or_else(|| {
                let mut screen = ghostty_vt::Terminal::new(spawn.cols, spawn.rows, self.history_bytes());
                if restore_screen && let Some(old) = self.take_saved_screen(id) {
                    screen.write(&old.replay());
                    screen.write(if resuming { RESUMING } else { RESTORED });
                    // ConPTY paints a new console from the top left: move what was there into history.
                    if cfg!(windows) {
                        screen.write(&b"\n".repeat(spawn.rows as usize));
                        screen.write(b"\x1b[H");
                    }
                }
                screen
            });
            screen.set_xtversion(&identity);
            st.screens.insert(id, screen);
            if !resuming {
                st.afar_notes.remove(&id);
            }
            // Claim and queue the snapshot before sending: a slow holder never gets a second spawn.
            // If a crash leaves the spawn unrecorded, the next start kills it.
            self.save(&st);
            if let Some(link) = st.link(id) {
                link.send(&proto::json_frame(proto::SPAWN, id, &spawn));
            }
        }
        for was in cleared {
            self.emit_from(&mut st, "session", was.id(), serde_json::json!({"session": null}), Some(&was));
        }
        wait.map(Duration::from_millis)
    }
}

/// Start times, in order, for the terminals that resume (`true`): `spacing` ms apart from `first`.
/// The others get none.
fn slots(resuming: impl Iterator<Item = bool>, first: u64, spacing: u64) -> Vec<Option<u64>> {
    let mut next = first;
    resuming
        .map(|resumes| {
            resumes.then(|| {
                next += spacing;
                next - spacing
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::slots;
    use crate::terminals::{NewTerminal, Registry};

    #[test]
    fn resumes_get_slots_one_spacing_apart_and_shells_none() {
        let five = std::iter::repeat_n(true, 5);
        assert_eq!(slots(five, 1000, 250), [1000, 1250, 1500, 1750, 2000].map(Some));
        let mixed = [false, true, false, true, true].into_iter();
        assert_eq!(slots(mixed, 1000, 250), [None, Some(1000), None, Some(1250), Some(1500)]);
        assert_eq!(slots([true, true].into_iter(), 7, 0), [Some(7), Some(7)], "0 starts them together");
    }

    #[test]
    fn retries_back_off_forever_and_reset_only_after_a_stable_program() {
        let mut reg = Registry::default();
        let id = reg.create(NewTerminal { argv: vec!["sh".into()], keep: true, ..Default::default() }, 0).unwrap();
        let t = reg.terminals.get_mut(&id).unwrap();
        for delay in [1500, 3000, 6000, 12_000, 30_000, 60_000, 60_000] {
            t.schedule_restart(100_000);
            assert_eq!(t.restart_delay_ms, delay);
            assert_eq!(t.restart_after_ms, 100_000 + delay);
        }
        t.program_started_ms = Some(90_001);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 60_000, "a short-lived program does not reset retries");
        t.program_started_ms = Some(90_000);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 1500);
        t.schedule_restart(100_000);
        assert_eq!(t.restart_delay_ms, 3000);
        assert!(t.is_live());
    }
}
