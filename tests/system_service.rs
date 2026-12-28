//! Exercises the real system launchd domain with disposable, uniquely labeled
//! jobs. It needs passwordless sudo and a GUI login session, so it is ignored
//! by default and run explicitly by CI:
//!
//! `cargo test --test system_service -- --ignored --exact service_commands_manage_a_daemon_that_controls_gui_agents`

mod support;

use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};
use support::{send_request, unused_loopback_address};

const ADDRESS_ENV: &str = "ROUSED_SYSTEM_TEST_ADDRESS";
const WAIT_TIMEOUT: Duration = Duration::from_secs(20);

#[test]
#[ignore = "requires passwordless sudo and changes the system launchd domain"]
fn service_commands_manage_a_daemon_that_controls_gui_agents() {
    let directory = tempfile::tempdir().expect("create system-service directory");
    // SAFETY: getuid takes no arguments and has no safety preconditions.
    let uid = unsafe { libc::getuid() };
    assert_ne!(uid, 0, "run this test as a regular user");
    let gateway = unused_loopback_address();
    let target = unused_loopback_address();
    let daemon_label = format!("net.test.roused.daemon.{}", std::process::id());
    let agent_label = format!("net.test.roused.agent.{}", std::process::id());
    let config = directory.path().join("roused.toml");
    let home = env::var("HOME").expect("HOME is set");
    // The stop check succeeds only when the daemon provides the user's HOME.
    fs::write(
        &config,
        format!(
            "listen = \"{gateway}\"\n\n[[services]]\nhost = \"agent.apps.test\"\nupstream = \"{target}\"\nlaunchd_label = \"{agent_label}\"\nidle_timeout_seconds = 1\ncan_stop_command = [\"/bin/sh\", \"-c\", 'test \"$HOME\" = \"{home}\"']\n"
        ),
    )
    .expect("write gateway configuration");
    let _cleanup = Cleanup {
        daemon_label: daemon_label.clone(),
        agent_target: format!("gui/{uid}/{agent_label}"),
    };
    bootstrap_agent(directory.path(), uid, &agent_label, target);

    let conflict = install(&agent_label, &config, directory.path());
    assert_eq!(conflict.status.code(), Some(2));
    assert!(stderr(&conflict).contains("still set up as a LaunchAgent"));

    let unprivileged = service(false, "install", &daemon_label, |command| {
        command.arg("--config").arg(&config);
    });
    assert_eq!(unprivileged.status.code(), Some(2));
    assert!(stderr(&unprivileged).contains("sudo"));

    assert_success(&install(&daemon_label, &config, directory.path()));
    let first_pid = running_pid(&daemon_label);
    let owner = Command::new("/bin/ps")
        .args(["-o", "uid=", "-p", &first_pid])
        .output()
        .expect("inspect gateway owner");
    assert_eq!(stdout(&owner).trim(), uid.to_string());

    let duplicate = install(&daemon_label, &config, directory.path());
    assert_eq!(duplicate.status.code(), Some(2));
    assert!(stderr(&duplicate).contains("already installed"));

    // A system-domain gateway can wake and stop a current-user GUI agent.
    wait_until("the agent answers through the daemon", || {
        send_request(
            gateway,
            b"GET / HTTP/1.1\r\nHost: agent.apps.test\r\nConnection: close\r\n\r\n",
        )
        .is_ok_and(|response| response.status == 200)
    });
    wait_until("the daemon stops the idle agent", || {
        TcpStream::connect(target).is_err()
    });

    // Restart needs no sudo and refuses to stop a gateway it cannot replace.
    let valid = fs::read(&config).expect("read valid configuration");
    fs::write(&config, "services = [").expect("write invalid configuration");
    let rejected = simple(false, "restart", &daemon_label);
    assert_eq!(rejected.status.code(), Some(2));
    assert_eq!(running_pid(&daemon_label), first_pid);
    fs::write(&config, valid).expect("restore configuration");
    assert_success(&simple(false, "restart", &daemon_label));
    assert_ne!(running_pid(&daemon_label), first_pid);

    assert_success(&simple(true, "stop", &daemon_label));
    let stopped = simple(false, "status", &daemon_label);
    assert_eq!(stopped.status.code(), Some(1));
    assert!(stdout(&stopped).contains("stopped"));
    assert_success(&simple(true, "start", &daemon_label));
    running_pid(&daemon_label);

    assert_success(&simple(true, "uninstall", &daemon_label));
    assert!(!daemon_plist(&daemon_label).exists());
    let removed = simple(false, "status", &daemon_label);
    assert_eq!(removed.status.code(), Some(1));
    assert!(stdout(&removed).contains("not installed"));
}

#[test]
#[ignore = "entry point for the disposable current-user LaunchAgent fixture"]
fn system_service_agent_entry() {
    let address = env::var(ADDRESS_ENV).expect("agent fixture address");
    let listener = TcpListener::bind(address).expect("bind agent fixture");
    for stream in listener.incoming() {
        let mut stream = stream.expect("accept agent fixture connection");
        let mut request = [0; 4096];
        // Readiness probes connect and close without sending a request.
        if stream.read(&mut request).is_ok_and(|length| length > 0) {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
    }
}

struct Cleanup {
    daemon_label: String,
    agent_target: String,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if daemon_plist(&self.daemon_label).exists() {
            let _ = simple(true, "uninstall", &self.daemon_label);
        }
        let _ = Command::new("/bin/launchctl")
            .args(["bootout", &self.agent_target])
            .output();
    }
}

fn bootstrap_agent(directory: &Path, uid: u32, label: &str, address: SocketAddr) {
    let plist = directory.join("agent.plist");
    let executable = env::current_exe().expect("resolve test executable");
    fs::write(
        &plist,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n<dict>\n  <key>Label</key><string>{label}</string>\n  <key>ProgramArguments</key>\n  <array>\n    <string>{}</string>\n    <string>--ignored</string>\n    <string>--exact</string>\n    <string>system_service_agent_entry</string>\n  </array>\n  <key>EnvironmentVariables</key>\n  <dict><key>{ADDRESS_ENV}</key><string>{address}</string></dict>\n  <key>RunAtLoad</key><false/>\n  <key>KeepAlive</key><false/>\n</dict>\n</plist>\n",
            executable.display()
        ),
    )
    .expect("write agent plist");
    let output = Command::new("/bin/launchctl")
        .args(["bootstrap", &format!("gui/{uid}")])
        .arg(&plist)
        .output()
        .expect("bootstrap agent fixture");
    assert_success(&output);
}

fn install(label: &str, config: &Path, log_dir: &Path) -> Output {
    service(true, "install", label, |command| {
        command
            .arg("--config")
            .arg(config)
            .arg("--log-dir")
            .arg(log_dir);
    })
}

fn simple(sudo: bool, action: &str, label: &str) -> Output {
    service(sudo, action, label, |_| {})
}

fn service(
    sudo: bool,
    action: &str,
    label: &str,
    add_arguments: impl FnOnce(&mut Command),
) -> Output {
    let program = env!("CARGO_BIN_EXE_roused");
    let mut command = if sudo {
        let mut command = Command::new("/usr/bin/sudo");
        command.args(["-n", program]);
        command
    } else {
        Command::new(program)
    };
    command.args(["service", action, "--label", label]);
    add_arguments(&mut command);
    command.output().expect("run roused service command")
}

fn running_pid(label: &str) -> String {
    let status = simple(false, "status", label);
    assert_success(&status);
    let status = stdout(&status);
    status
        .split_once("running (pid ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .unwrap_or_else(|| panic!("status has no pid: {status}"))
        .0
        .to_owned()
}

fn daemon_plist(label: &str) -> PathBuf {
    Path::new("/Library/LaunchDaemons").join(format!("{label}.plist"))
}

fn wait_until(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting: {description}"
        );
        thread::sleep(Duration::from_millis(200));
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        stdout(output),
        stderr(output)
    );
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
