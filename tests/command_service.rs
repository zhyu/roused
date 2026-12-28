mod support;

use std::fs;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use support::{ProxyProcess, read_request, send_request, unused_loopback_address, write_response};

const ADDRESS_ENV: &str = "ROUSED_COMMAND_FIXTURE_ADDRESS";
const WAIT_TIMEOUT: Duration = Duration::from_secs(10);

struct CommandFixture {
    directory: tempfile::TempDir,
    upstream: SocketAddr,
}

impl CommandFixture {
    /// The start script leaves a background service behind and exits, as a
    /// self-managing CLI does. The stop script only requests termination.
    fn new() -> Self {
        let directory = tempfile::tempdir().expect("create command fixture directory");
        let upstream = unused_loopback_address();
        let fixture = Self {
            directory,
            upstream,
        };
        let root = fixture.directory.path().display().to_string();
        let test_binary = std::env::current_exe().expect("locate test binary");
        fixture.write_script(
            "start",
            &format!(
                "echo \"$1 $$ $(ps -o pgid= -p $$)\" >> '{root}/start.log'\n\
                 {ADDRESS_ENV}={upstream} '{}' --ignored --exact service_child_entry &\n\
                 echo $! > '{root}/pid'\n",
                test_binary.display()
            ),
        );
        fixture.write_script(
            "stop",
            &format!("echo stop >> '{root}/stop.log'\nkill \"$(cat '{root}/pid')\"\n"),
        );
        fixture
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.path().join(name)
    }

    fn write_script(&self, name: &str, body: &str) {
        let path = self.path(name);
        fs::write(&path, format!("#!/bin/sh\n{body}")).expect("write fixture script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
            .expect("make fixture script executable");
    }

    fn lines(&self, name: &str) -> Vec<String> {
        fs::read_to_string(self.path(name))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn spawn_proxy(&self) -> ProxyProcess {
        ProxyProcess::spawn_with_stderr_capture(|listen| {
            format!(
                "listen = \"{listen}\"\n\n[[services]]\nhost = \"command.apps.test\"\nupstream = \"{}\"\nstart_command = [\"{}\", \"private-argument\"]\nstop_command = [\"{}\"]\nidle_timeout_seconds = 2\n",
                self.upstream,
                self.path("start").display(),
                self.path("stop").display(),
            )
        })
    }
}

impl Drop for CommandFixture {
    fn drop(&mut self) {
        if let Ok(pid) = fs::read_to_string(self.path("pid"))
            && TcpStream::connect(self.upstream).is_ok()
            && let Ok(pid) = pid.trim().parse::<libc::pid_t>()
        {
            // SAFETY: the fixture service with this PID is still listening.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
    }
}

fn status(proxy: &ProxyProcess) -> u16 {
    send_request(
        proxy.address(),
        b"GET / HTTP/1.1\r\nHost: command.apps.test\r\n\r\n",
    )
    .expect("request command service")
    .status
}

fn wait_until(description: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT_TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out: {description}");
        thread::sleep(Duration::from_millis(100));
    }
}

fn is_closed(address: SocketAddr) -> bool {
    TcpStream::connect(address).is_err()
}

#[test]
fn command_service_wakes_idles_stops_and_is_cleaned_up_at_shutdown() {
    let fixture = CommandFixture::new();
    let mut proxy = fixture.spawn_proxy();

    assert_eq!(status(&proxy), 503);
    wait_until("service answers after its start command", || {
        status(&proxy) == 200
    });
    let starts = fixture.lines("start.log");
    assert_eq!(starts.len(), 1, "{starts:?}");
    let fields = starts[0].split_whitespace().collect::<Vec<_>>();
    assert_eq!(fields[0], "private-argument");
    assert_eq!(
        fields[1], fields[2],
        "start command did not lead its own process group"
    );
    assert!(!fixture.path("stop.log").exists());

    wait_until("idle service is stopped", || is_closed(fixture.upstream));
    assert_eq!(fixture.lines("stop.log"), ["stop"]);
    wait_until("stop is confirmed", || {
        proxy.stderr_contents().contains("is no longer listening")
    });

    // A confirmed stop makes the next request start the service immediately.
    assert_eq!(status(&proxy), 503);
    wait_until("service answers after its second start", || {
        status(&proxy) == 200
    });
    assert_eq!(fixture.lines("start.log").len(), 2);

    proxy.send_signal(libc::SIGTERM);
    assert!(proxy.wait_for_exit(WAIT_TIMEOUT).success());
    assert!(is_closed(fixture.upstream));
    assert_eq!(fixture.lines("stop.log"), ["stop", "stop"]);

    let log = proxy.stderr_contents();
    assert!(
        log.contains("start command completed for configured service command.apps.test"),
        "{log}"
    );
    assert!(!log.contains("private-argument"), "{log}");
    assert!(!log.contains("launchctl"), "{log}");
}

#[test]
fn requests_during_a_slow_stop_neither_reach_nor_restart_the_service() {
    let fixture = CommandFixture::new();
    let root = fixture.directory.path().display().to_string();
    fixture.write_script(
        "stop",
        &format!(
            "echo stop >> '{root}/stop.log'\nwhile [ ! -e '{root}/release' ]; do sleep 0.1; done\nkill \"$(cat '{root}/pid')\"\n"
        ),
    );
    let proxy = fixture.spawn_proxy();
    wait_until("service answers", || status(&proxy) == 200);
    wait_until("stop command starts", || fixture.path("stop.log").exists());

    assert!(!is_closed(fixture.upstream));
    assert_eq!(status(&proxy), 503);
    assert_eq!(fixture.lines("start.log").len(), 1);

    fs::write(fixture.path("release"), "").expect("release stop command");
    wait_until("service restarts after the stop finishes", || {
        status(&proxy) == 200
    });
    assert_eq!(fixture.lines("start.log").len(), 2);
}

#[test]
#[ignore = "entry point for the background service left by the start script"]
fn service_child_entry() {
    let Ok(address) = std::env::var(ADDRESS_ENV) else {
        return;
    };
    let listener = TcpListener::bind(address).expect("bind fixture service");
    for stream in listener.incoming() {
        let mut stream = stream.expect("accept fixture connection");
        // Readiness probes connect and close without sending a request.
        if read_request(&mut stream).is_ok() {
            let _ = write_response(&mut stream, "200 OK", [("Connection", "close")], b"ready");
        }
    }
}
