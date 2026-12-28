use std::net::SocketAddr;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;

const LAUNCHCTL_PATH: &str = "/bin/launchctl";
const READINESS_TIMEOUT: Duration = Duration::from_millis(100);
pub(crate) const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const START_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);
/// Bounds the stop command and the wait for the upstream port to close together.
pub(crate) const STOP_COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const RETRY_COOLDOWN: Duration = Duration::from_secs(5);
/// A start command need not be idempotent while the service it started is still
/// booting, unlike `launchctl kickstart`, so allow a longer startup window.
pub(crate) const START_COMMAND_GRACE: Duration = Duration::from_secs(30);

/// How Roused starts and stops one managed service.
#[derive(Debug)]
pub(crate) enum ServiceControl {
    Launchd {
        label: String,
        user_id: u32,
    },
    Commands {
        host: String,
        upstream: SocketAddr,
        start: Vec<String>,
        stop: Vec<String>,
    },
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct CommandSpec {
    pub(crate) program: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) timeout: Duration,
    /// launchd kills what remains in a job's process group when the job exits.
    /// Operator commands get their own group so that a service they leave
    /// behind survives a gateway exit.
    pub(crate) own_process_group: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CommandOutcome {
    Succeeded,
    NotExecuted,
    Failed(Option<ExitStatus>),
    TimedOut,
}

impl ServiceControl {
    /// The identifier used in logs.
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Launchd { label, .. } => label,
            Self::Commands { host, .. } => host,
        }
    }

    pub(crate) fn start_action(&self) -> &'static str {
        match self {
            Self::Launchd { .. } => "launchctl kickstart",
            Self::Commands { .. } => "start command",
        }
    }

    pub(crate) fn stop_action(&self) -> &'static str {
        match self {
            Self::Launchd { .. } => "launchctl stop",
            Self::Commands { .. } => "stop command",
        }
    }

    pub(crate) fn start_spec(&self) -> CommandSpec {
        match self {
            Self::Launchd { label, user_id } => launchctl_spec(vec![
                "kickstart".to_owned(),
                format!("gui/{user_id}/{label}"),
            ]),
            Self::Commands { start, .. } => operator_spec(start, START_COMMAND_TIMEOUT),
        }
    }

    pub(crate) fn stop_spec(&self) -> CommandSpec {
        match self {
            Self::Launchd { label, user_id } => launchctl_spec(vec![
                "kill".to_owned(),
                "SIGTERM".to_owned(),
                format!("gui/{user_id}/{label}"),
            ]),
            Self::Commands { stop, .. } => operator_spec(stop, STOP_COMMAND_TIMEOUT),
        }
    }

    pub(crate) fn cooldown_after_start(&self, outcome: &CommandOutcome) -> Duration {
        match (self, outcome) {
            (Self::Commands { .. }, CommandOutcome::Succeeded) => START_COMMAND_GRACE,
            _ => RETRY_COOLDOWN,
        }
    }

    /// The port that shows whether a stop command took effect. `launchctl kill`
    /// is best effort and is not observed.
    pub(crate) fn stop_confirmation(&self) -> Option<SocketAddr> {
        match self {
            Self::Launchd { .. } => None,
            Self::Commands { upstream, .. } => Some(*upstream),
        }
    }
}

impl CommandOutcome {
    /// Logs the result under the caller's module, without the command's
    /// arguments, which may be private.
    pub(crate) fn log(&self, target: &str, action: &str, service: &str) {
        let subject = format!("for configured service {service}");
        match self {
            Self::Succeeded => log::info!(target: target, "{action} completed {subject}"),
            Self::NotExecuted => {
                log::warn!(target: target, "{action} failed {subject} (could not be executed)")
            }
            Self::Failed(Some(status)) => {
                log::warn!(target: target, "{action} failed {subject} ({status})")
            }
            Self::Failed(None) => log::warn!(target: target, "{action} failed {subject}"),
            Self::TimedOut => log::warn!(target: target, "{action} timed out {subject}"),
        }
    }
}

fn launchctl_spec(arguments: Vec<String>) -> CommandSpec {
    CommandSpec {
        program: LAUNCHCTL_PATH.to_owned(),
        arguments,
        timeout: LAUNCHCTL_TIMEOUT,
        own_process_group: false,
    }
}

fn operator_spec(argv: &[String], timeout: Duration) -> CommandSpec {
    let (program, arguments) = argv
        .split_first()
        .expect("validated service command is nonempty");
    CommandSpec {
        program: program.clone(),
        arguments: arguments.to_vec(),
        timeout,
        own_process_group: true,
    }
}

pub(crate) async fn upstream_is_ready(upstream: SocketAddr) -> bool {
    matches!(
        timeout(READINESS_TIMEOUT, TcpStream::connect(upstream)).await,
        Ok(Ok(_))
    )
}

pub(crate) fn spawn_command(spec: &CommandSpec) -> Option<Child> {
    let mut command = Command::new(&spec.program);
    command
        .args(&spec.arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if spec.own_process_group {
        command.process_group(0);
    }
    command.spawn().ok()
}

pub(crate) async fn finish_command(mut child: Child, spec: &CommandSpec) -> CommandOutcome {
    match timeout(spec.timeout, child.wait()).await {
        Ok(Ok(status)) if status.success() => CommandOutcome::Succeeded,
        Ok(status) => CommandOutcome::Failed(status.ok()),
        Err(_) => {
            if spec.own_process_group
                && let Some(process_group) = child.id()
            {
                // SAFETY: killpg has no memory-safety preconditions. The child
                // leads this group and is unreaped, so its ID is not reused.
                unsafe { libc::killpg(process_group as libc::pid_t, libc::SIGKILL) };
            }
            terminate_timed_out_child(&mut child).await;
            CommandOutcome::TimedOut
        }
    }
}

pub(crate) async fn run_command(spec: &CommandSpec) -> CommandOutcome {
    match spawn_command(spec) {
        Some(child) => finish_command(child, spec).await,
        None => CommandOutcome::NotExecuted,
    }
}

pub(crate) async fn terminate_timed_out_child(child: &mut Child) {
    let _ = child.start_kill();
    let _ = timeout(Duration::from_secs(1), child.wait()).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Instant;

    fn commands() -> ServiceControl {
        ServiceControl::Commands {
            host: "command.apps.test".to_owned(),
            upstream: "127.0.0.1:19001".parse().unwrap(),
            start: vec!["/opt/test/cli".to_owned(), "$(start)".to_owned()],
            stop: vec!["/opt/test/cli".to_owned(), "stop".to_owned()],
        }
    }

    fn spec(program: &str, arguments: &[&str], timeout: Duration) -> CommandSpec {
        CommandSpec {
            program: program.to_owned(),
            arguments: arguments.iter().map(|&value| value.to_owned()).collect(),
            timeout,
            own_process_group: true,
        }
    }

    #[test]
    fn launchctl_commands_are_fixed_and_have_no_force_flag() {
        let control = ServiceControl::Launchd {
            label: "net.test.wake".to_owned(),
            user_id: 502,
        };
        assert_eq!(
            control.start_spec(),
            CommandSpec {
                program: "/bin/launchctl".to_owned(),
                arguments: vec!["kickstart".to_owned(), "gui/502/net.test.wake".to_owned()],
                timeout: Duration::from_secs(5),
                own_process_group: false,
            }
        );
        assert_eq!(
            control.stop_spec(),
            CommandSpec {
                program: "/bin/launchctl".to_owned(),
                arguments: vec![
                    "kill".to_owned(),
                    "SIGTERM".to_owned(),
                    "gui/502/net.test.wake".to_owned(),
                ],
                timeout: Duration::from_secs(5),
                own_process_group: false,
            }
        );
        assert_eq!(
            control.cooldown_after_start(&CommandOutcome::Succeeded),
            RETRY_COOLDOWN
        );
        assert!(control.stop_confirmation().is_none());
    }

    #[test]
    fn operator_commands_keep_literal_argv_and_fixed_timeouts() {
        let control = commands();
        assert_eq!(
            control.start_spec(),
            spec("/opt/test/cli", &["$(start)"], Duration::from_secs(30))
        );
        assert_eq!(
            control.stop_spec(),
            spec("/opt/test/cli", &["stop"], Duration::from_secs(10))
        );
        assert_eq!(
            control.cooldown_after_start(&CommandOutcome::Succeeded),
            START_COMMAND_GRACE
        );
        assert_eq!(
            control.cooldown_after_start(&CommandOutcome::TimedOut),
            RETRY_COOLDOWN
        );
        assert!(control.stop_confirmation().is_some());
    }

    #[tokio::test]
    async fn command_outcomes_are_distinguished() {
        let limit = Duration::from_secs(5);
        assert_eq!(
            run_command(&spec("/bin/sh", &["-c", "exit 0"], limit)).await,
            CommandOutcome::Succeeded
        );
        let CommandOutcome::Failed(Some(status)) =
            run_command(&spec("/bin/sh", &["-c", "exit 3"], limit)).await
        else {
            panic!("nonzero exit was not reported as a failure");
        };
        assert_eq!(status.code(), Some(3));
        assert_eq!(
            run_command(&spec("/path/that/does/not/exist", &[], limit)).await,
            CommandOutcome::NotExecuted
        );
    }

    #[tokio::test]
    async fn timeout_terminates_the_whole_command_group_promptly() {
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("survived");
        let started = Instant::now();
        let outcome = run_command(&spec(
            "/bin/sh",
            &[
                "-c",
                "(sleep 1; : > \"$0\") & wait",
                marker.to_str().unwrap(),
            ],
            Duration::from_millis(200),
        ))
        .await;
        assert_eq!(outcome, CommandOutcome::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(1_300)).await;
        assert!(!marker.exists(), "timed-out command left a descendant");
    }

    #[tokio::test]
    async fn readiness_reflects_the_loopback_listener() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        assert!(upstream_is_ready(address).await);
        drop(listener);
        let deadline = Instant::now() + Duration::from_secs(1);
        while upstream_is_ready(address).await && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!upstream_is_ready(address).await);
    }
}
