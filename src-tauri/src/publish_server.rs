//! Keeping the tailnet publish server running.
//!
//! The claude repo's `tailnet_publish.py` serves every file a session
//! publishes on the tailnet from one loopback server per machine. `tailscale
//! serve` keeps its mappings across a reboot and the server does not, so
//! without an owner a link published before the reboot answers 502 until some
//! session publishes again, and the server, once started, runs as a leftover of
//! whichever session started it. Where `config.publish_server_script` names the
//! script, a worker runs its `ensure` command at start and every [`CHECK_MS`],
//! which starts the server unless it answers and replaces one an older copy of
//! the script started. Everything else about the server is the script's: its
//! port, its protocol version, how it detaches, and the session variables it
//! starts without, so no session's leftovers claim it.
//!
//! Logged `publish_server` with an `outcome` of `started`, `replaced`,
//! `running` or `failed` ([`should_log`] says when).

use std::process::{Command, Output};
use std::time::Duration;

use tauri::{AppHandle, Manager};

/// How often the worker asks. A publish starts the server itself, so this
/// bounds only how long a link published earlier stays dead after a crash.
const CHECK_MS: u64 = 60_000;

/// Above the script's own waits: up to 5s for an older server to exit and 5s
/// for a new one to answer.
const ENSURE_TIMEOUT: Duration = Duration::from_secs(20);

/// What one `ensure` reported.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    /// The server already answered.
    Running,
    /// Nothing answered, and the script started the server.
    Started,
    /// A server an older copy of the script started was stopped and replaced.
    Replaced,
    /// The script could not make the server answer, or could not be run; the
    /// text is its reason.
    Failed(String),
}

impl Outcome {
    fn slug(&self) -> &'static str {
        match self {
            Outcome::Running => "running",
            Outcome::Started => "started",
            Outcome::Replaced => "replaced",
            Outcome::Failed(_) => "failed",
        }
    }
}

/// The outcome a run of `ensure` reports: the one word it prints on success,
/// or the reason it gave for failing.
fn outcome_of(result: Result<Output, String>) -> Outcome {
    match result {
        Ok(out) => match String::from_utf8_lossy(&out.stdout).trim() {
            "running" => Outcome::Running,
            "started" => Outcome::Started,
            "replaced" => Outcome::Replaced,
            other => Outcome::Failed(format!("ensure answered {other:?}")),
        },
        Err(reason) => Outcome::Failed(reason),
    }
}

/// Whether a pass's outcome is logged: a start or a replacement every time,
/// since each is a server that was not answering, and otherwise only a change,
/// so a healthy server costs one line per dashboard start and a broken script
/// one line per distinct reason.
fn should_log(last: Option<&Outcome>, now: &Outcome) -> bool {
    matches!(now, Outcome::Started | Outcome::Replaced) || last != Some(now)
}

fn ensure(script: &str) -> Outcome {
    let mut cmd = Command::new(crate::setup::PYTHON_CMD);
    cmd.arg(script).arg("ensure");
    outcome_of(crate::subprocess::run_checked(cmd, ENSURE_TIMEOUT))
}

/// Start the worker. It reads the setting every pass, so setting or clearing
/// `publish_server_script` takes effect within a pass; cleared, it stops
/// asking and leaves a running server alone.
pub fn spawn(app: AppHandle) {
    std::thread::Builder::new()
        .name("publish-server".into())
        .spawn(move || {
            let mut last: Option<Outcome> = None;
            loop {
                let script = app.try_state::<crate::config::ConfigState>().and_then(|c| c.config.lock().unwrap().publish_server_script.clone());
                match script {
                    Some(script) => {
                        let now = ensure(&script);
                        if should_log(last.as_ref(), &now) {
                            match &now {
                                Outcome::Failed(error) => tracing::warn!(decision = "publish_server", outcome = now.slug(), %script, %error, "the tailnet publish server is not running"),
                                _ => tracing::info!(decision = "publish_server", outcome = now.slug(), %script, "tailnet publish server checked"),
                            }
                        }
                        last = Some(now);
                    }
                    None => last = None,
                }
                std::thread::sleep(Duration::from_millis(CHECK_MS));
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(stdout: &str) -> Result<Output, String> {
        Ok(Output { status: Default::default(), stdout: stdout.as_bytes().to_vec(), stderr: Vec::new() })
    }

    #[test]
    fn the_printed_word_is_the_outcome() {
        assert_eq!(outcome_of(output("running\n")), Outcome::Running);
        assert_eq!(outcome_of(output("started\r\n")), Outcome::Started);
        assert_eq!(outcome_of(output("replaced\n")), Outcome::Replaced);
    }

    #[test]
    fn anything_else_is_a_failure_naming_what_came_back() {
        assert_eq!(outcome_of(output("")), Outcome::Failed("ensure answered \"\"".into()));
        assert_eq!(outcome_of(Err("NOTE: 127.0.0.1:8788 is held by something else".into())), Outcome::Failed("NOTE: 127.0.0.1:8788 is held by something else".into()));
    }

    #[test]
    fn starts_always_log_and_steady_states_log_on_change() {
        let failed = |why: &str| Outcome::Failed(why.into());
        assert!(should_log(None, &Outcome::Running));
        assert!(!should_log(Some(&Outcome::Running), &Outcome::Running));
        assert!(should_log(Some(&Outcome::Started), &Outcome::Running));
        assert!(should_log(Some(&Outcome::Started), &Outcome::Started));
        assert!(should_log(Some(&Outcome::Running), &Outcome::Replaced));
        assert!(should_log(Some(&Outcome::Running), &failed("a")));
        assert!(!should_log(Some(&failed("a")), &failed("a")));
        assert!(should_log(Some(&failed("a")), &failed("b")));
    }
}
