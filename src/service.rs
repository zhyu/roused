//! Installation and control of the Roused gateway's own LaunchDaemon.
//!
//! These commands are the only system-domain launchd operations in Roused. The
//! running gateway never uses them; it stays unprivileged and controls targets
//! in `gui/$UID`.

use crate::config::{Config, valid_launchd_label};
use crate::setup::{DAEMON_PLIST_MARKER, DaemonUser, gateway_daemon_plist_xml};
use std::env;
use std::error::Error;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

pub const DEFAULT_LABEL: &str = "io.github.zhyu.roused";

const LAUNCHCTL_PATH: &str = "/bin/launchctl";
const PLUTIL_PATH: &str = "/usr/bin/plutil";
const DAEMON_DIRECTORY: &str = "/Library/LaunchDaemons";
const POLL_INTERVAL: Duration = Duration::from_millis(200);
/// Slightly longer than the plist's `ExitTimeOut`.
const STOP_TIMEOUT: Duration = Duration::from_secs(35);
/// Allows for launchd's ten-second respawn throttle.
const START_TIMEOUT: Duration = Duration::from_secs(15);
/// A gateway that cannot bind or load TLS material exits well within this.
const STABLE_PERIOD: Duration = Duration::from_secs(2);

type Result<T> = std::result::Result<T, Box<dyn Error>>;

pub struct InstallOptions {
    pub label: String,
    pub config: PathBuf,
    pub user: Option<String>,
    pub log_dir: Option<PathBuf>,
    pub program: Option<PathBuf>,
}

struct Account {
    name: String,
    uid: u32,
    gid: u32,
    home: PathBuf,
}

#[derive(Debug, Eq, PartialEq)]
enum JobState {
    NotLoaded,
    Loaded { pid: Option<i32> },
}

pub fn install(options: InstallOptions) -> Result<()> {
    let label = options.label.as_str();
    let plist = daemon_plist_path(label)?;
    require_root("install")?;

    let user = options
        .user
        .or_else(|| env::var("SUDO_USER").ok())
        .ok_or("cannot determine which user should run the gateway; pass --user")?;
    let account = lookup_account(&user)?;
    if account.uid == 0 {
        return Err("the gateway must not run as root; pass --user with a regular user".into());
    }
    let program = match options.program {
        Some(program) => program,
        None => env::current_exe()
            .map_err(|error| format!("cannot determine the current executable path: {error}"))?,
    };
    if program
        .components()
        .any(|component| component.as_os_str() == "Cellar")
    {
        return Err(format!(
            "{} is a versioned Homebrew path that disappears on upgrade; pass --program with the stable path, such as /opt/homebrew/opt/roused/bin/roused",
            program.display()
        )
        .into());
    }
    let log_dir = options
        .log_dir
        .unwrap_or_else(|| account.home.join("Library/Logs"));
    let contents = gateway_daemon_plist_xml(
        label,
        &program,
        &options.config,
        &log_dir,
        DaemonUser {
            name: &account.name,
            home: &account.home,
        },
    )?;

    check_config_as(&account, &program, &options.config)?;
    reject_existing_agent(label, &account)?;
    if plist.exists() || job_state(label)? != JobState::NotLoaded {
        return Err(format!(
            "{label} is already installed; run `sudo roused service uninstall` first"
        )
        .into());
    }

    write_plist(&plist, contents.as_bytes())?;
    if let Err(error) = bootstrap(&plist) {
        // A daemon that never loaded must not appear unexpectedly at next boot.
        let _ = fs::remove_file(&plist);
        return Err(error);
    }
    println!("installed {}", plist.display());
    wait_until_running(label, None, START_TIMEOUT)?;
    println!("roused is running as {}", account.name);
    Ok(())
}

pub fn uninstall(label: &str) -> Result<()> {
    let plist = installed_plist(label)?;
    require_root("uninstall")?;
    if job_state(label)? != JobState::NotLoaded {
        bootout(label)?;
    }
    fs::remove_file(&plist)
        .map_err(|error| format!("cannot remove {}: {error}", plist.display()))?;
    println!("removed {}", plist.display());
    Ok(())
}

pub fn start(label: &str) -> Result<()> {
    let plist = installed_plist(label)?;
    require_root("start")?;
    if job_state(label)? == JobState::NotLoaded {
        bootstrap(&plist)?;
    }
    wait_until_running(label, None, START_TIMEOUT)?;
    println!("roused is running");
    Ok(())
}

pub fn stop(label: &str) -> Result<()> {
    installed_plist(label)?;
    require_root("stop")?;
    if job_state(label)? != JobState::NotLoaded {
        bootout(label)?;
    }
    println!("roused is stopped; it starts again at the next boot");
    Ok(())
}

/// Lets the gateway exit normally and relies on `KeepAlive` to replace it. The
/// gateway's own user may signal it, so this needs no root privileges.
pub fn restart(label: &str) -> Result<()> {
    let plist = installed_plist(label)?;
    let JobState::Loaded { pid } = job_state(label)? else {
        return Err("roused is not loaded; run `sudo roused service start`".into());
    };
    Config::load(Path::new(&plist_value(&plist, "ProgramArguments.1")?))?;

    // Without a process, launchd is already waiting to retry a failed start.
    if let Some(pid) = pid {
        // SAFETY: kill has no memory-safety preconditions.
        if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EPERM) {
                return Err(
                    "roused belongs to another user; run this command as that user or with sudo"
                        .into(),
                );
            }
            // An already-exited process is about to be replaced by launchd.
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(format!("cannot stop the running gateway: {error}").into());
            }
        }
    }
    wait_until_running(label, pid, STOP_TIMEOUT + START_TIMEOUT)?;
    println!("roused restarted");
    Ok(())
}

/// Returns whether the gateway is running.
pub fn status(label: &str) -> Result<bool> {
    let plist = daemon_plist_path(label)?;
    if !plist.exists() {
        println!("roused is not installed as a LaunchDaemon");
        return Ok(false);
    }
    let plist = installed_plist(label)?;
    let state = job_state(label)?;
    match state {
        JobState::Loaded { pid: Some(pid) } => println!("state:   running (pid {pid})"),
        JobState::Loaded { pid: None } => println!("state:   loaded but not running"),
        JobState::NotLoaded => println!("state:   stopped"),
    }
    println!("label:   {label}");
    println!("user:    {}", plist_value(&plist, "UserName")?);
    println!("program: {}", plist_value(&plist, "ProgramArguments.0")?);
    println!("config:  {}", plist_value(&plist, "ProgramArguments.1")?);
    println!("log:     {}", plist_value(&plist, "StandardErrorPath")?);
    println!("plist:   {}", plist.display());
    Ok(matches!(state, JobState::Loaded { pid: Some(_) }))
}

fn daemon_plist_path(label: &str) -> Result<PathBuf> {
    // Label validation excludes '/', so the path stays within the directory.
    if !valid_launchd_label(label) {
        return Err("launchd label is invalid".into());
    }
    Ok(Path::new(DAEMON_DIRECTORY).join(format!("{label}.plist")))
}

fn installed_plist(label: &str) -> Result<PathBuf> {
    let plist = daemon_plist_path(label)?;
    let contents = match fs::read_to_string(&plist) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(format!("{label} is not installed as a LaunchDaemon").into());
        }
        Err(error) => return Err(format!("cannot read {}: {error}", plist.display()).into()),
    };
    if !contents.contains(DAEMON_PLIST_MARKER) {
        return Err(format!(
            "{} was not created by `roused service install`",
            plist.display()
        )
        .into());
    }
    Ok(plist)
}

fn require_root(command: &str) -> Result<()> {
    // SAFETY: geteuid takes no arguments and has no safety preconditions.
    if unsafe { libc::geteuid() } != 0 {
        return Err(
            format!("`service {command}` needs root; run `sudo roused service {command}`").into(),
        );
    }
    Ok(())
}

fn lookup_account(name: &str) -> Result<Account> {
    let c_name = CString::new(name).map_err(|_| "user name contains a NUL byte")?;
    // SAFETY: c_name is a valid C string, and the setup commands are
    // single-threaded, so the static passwd entry is copied before any reuse.
    unsafe {
        let entry = libc::getpwnam(c_name.as_ptr());
        if entry.is_null() {
            return Err(format!("unknown user: {name}").into());
        }
        let home = CStr::from_ptr((*entry).pw_dir);
        Ok(Account {
            name: name.to_owned(),
            uid: (*entry).pw_uid,
            gid: (*entry).pw_gid,
            home: PathBuf::from(OsStr::from_bytes(home.to_bytes())),
        })
    }
}

/// Validates with the target user's permissions, which also proves that the
/// user can execute the selected program and read the configuration.
fn check_config_as(account: &Account, program: &Path, config: &Path) -> Result<()> {
    let output = Command::new(program)
        .arg("check-config")
        .arg(config)
        .current_dir("/")
        .uid(account.uid)
        .gid(account.gid)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{} cannot run {}: {error}", account.name, program.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(detail.strip_prefix("roused: ").unwrap_or(detail).into());
    }
    Ok(())
}

/// A leftover per-user gateway would compete for the same listeners.
fn reject_existing_agent(label: &str, account: &Account) -> Result<()> {
    let agent_plist = account
        .home
        .join("Library/LaunchAgents")
        .join(format!("{label}.plist"));
    let mut loaded = false;
    for domain in ["gui", "user"] {
        let target = format!("{domain}/{}/{label}", account.uid);
        loaded |= launchctl(&["print", &target])?.status.success();
    }
    if loaded || agent_plist.exists() {
        return Err(format!(
            "{label} is still set up as a LaunchAgent for {}; as that user, run `launchctl bootout gui/{}/{label}` and remove {}",
            account.name,
            account.uid,
            agent_plist.display()
        )
        .into());
    }
    Ok(())
}

fn write_plist(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    // launchd rejects group- or world-writable plists; do not depend on umask.
    let written = file
        .write_all(contents)
        .and_then(|()| file.set_permissions(Permissions::from_mode(0o644)));
    if let Err(error) = written {
        let _ = fs::remove_file(path);
        return Err(format!("cannot write {}: {error}", path.display()).into());
    }
    Ok(())
}

fn launchctl(arguments: &[&str]) -> Result<Output> {
    Command::new(LAUNCHCTL_PATH)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {LAUNCHCTL_PATH}: {error}").into())
}

fn bootstrap(plist: &Path) -> Result<()> {
    let plist = plist.to_str().ok_or("plist path must be valid UTF-8")?;
    let output = launchctl(&["bootstrap", "system", plist])?;
    if !output.status.success() {
        return Err(launchctl_error("bootstrap", &output).into());
    }
    Ok(())
}

fn bootout(label: &str) -> Result<()> {
    let output = launchctl(&["bootout", &format!("system/{label}")])?;
    // bootout can return before a draining gateway exits, so the job's absence
    // is authoritative rather than the command's exit status.
    let deadline = Instant::now() + STOP_TIMEOUT;
    while job_state(label)? != JobState::NotLoaded {
        if Instant::now() >= deadline {
            return Err(launchctl_error("bootout", &output).into());
        }
        sleep(POLL_INTERVAL);
    }
    Ok(())
}

fn launchctl_error(command: &str, output: &Output) -> String {
    format!(
        "launchctl {command} did not succeed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn job_state(label: &str) -> Result<JobState> {
    let output = launchctl(&["print", &format!("system/{label}")])?;
    if !output.status.success() {
        return Ok(JobState::NotLoaded);
    }
    Ok(JobState::Loaded {
        pid: parse_pid(&String::from_utf8_lossy(&output.stdout)),
    })
}

fn parse_pid(description: &str) -> Option<i32> {
    description
        .lines()
        .find_map(|line| line.trim().strip_prefix("pid = "))
        .and_then(|pid| pid.parse().ok())
        .filter(|pid| *pid > 0)
}

/// Waits for a process other than `previous` to survive its startup checks.
fn wait_until_running(label: &str, previous: Option<i32>, limit: Duration) -> Result<()> {
    let deadline = Instant::now() + limit;
    let mut candidate: Option<(i32, Instant)> = None;
    loop {
        let pid = match job_state(label)? {
            JobState::Loaded { pid } => pid.filter(|pid| Some(*pid) != previous),
            JobState::NotLoaded => None,
        };
        candidate = match (pid, candidate) {
            (Some(pid), Some((seen, since))) if pid == seen => {
                if since.elapsed() >= STABLE_PERIOD {
                    return Ok(());
                }
                candidate
            }
            (Some(pid), _) => Some((pid, Instant::now())),
            (None, _) => None,
        };
        if Instant::now() >= deadline {
            let log = plist_value(&daemon_plist_path(label)?, "StandardErrorPath")?;
            return Err(format!("the gateway did not stay running; see {log}").into());
        }
        sleep(POLL_INTERVAL);
    }
}

fn plist_value(plist: &Path, key: &str) -> Result<String> {
    let output = Command::new(PLUTIL_PATH)
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(plist)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {PLUTIL_PATH}: {error}"))?;
    if !output.status.success() {
        return Err(format!("cannot read {key} from {}", plist.display()).into());
    }
    let value = String::from_utf8(output.stdout)?;
    Ok(value.strip_suffix('\n').unwrap_or(&value).to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_only_a_live_process_id() {
        let running = "system/net.example = {\n\tstate = running\n\n\tpid = 4312\n}\n";
        assert_eq!(parse_pid(running), Some(4312));
        assert_eq!(
            parse_pid("system/net.example = {\n\tstate = spawn scheduled\n}\n"),
            None
        );
        assert_eq!(parse_pid("\tpid = 0\n"), None);
    }

    #[test]
    fn plist_path_rejects_labels_that_could_leave_the_directory() {
        assert_eq!(
            daemon_plist_path("net.example.roused").unwrap(),
            Path::new("/Library/LaunchDaemons/net.example.roused.plist")
        );
        assert!(daemon_plist_path("../net.example").is_err());
    }
}
