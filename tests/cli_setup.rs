use roused::config::Config;
use roused::setup::{DaemonUser, gateway_daemon_plist_xml};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn init_config_is_deterministic_valid_and_demonstrates_two_services() {
    let directory = tempfile::tempdir().expect("create configuration test directory");
    let first_path = directory.path().join("first.toml");
    let second_path = directory.path().join("second.toml");

    for path in [&first_path, &second_path] {
        let mut command = roused_command();
        command.arg("init-config").arg(path);
        let output = run_to_exit(command);
        assert_success(&output);
        let stdout = stdout(&output);
        assert!(stdout.contains(&path.display().to_string()), "{stdout}");
        assert!(stdout.contains("check-config"), "{stdout}");
    }

    let first = fs::read_to_string(&first_path).expect("read first generated configuration");
    let second = fs::read_to_string(&second_path).expect("read second generated configuration");
    assert_eq!(first, second, "starter configuration is not deterministic");
    assert_eq!(first.matches("[[services]]").count(), 2);

    let config = Config::load(&first_path).expect("parse generated configuration");
    let services = config.services().collect::<Vec<_>>();
    assert_eq!(services.len(), 2);
    assert_eq!(
        services
            .iter()
            .map(|service| service.host())
            .collect::<HashSet<_>>()
            .len(),
        2
    );
    assert_eq!(
        services
            .iter()
            .map(|service| service.upstream())
            .collect::<HashSet<_>>()
            .len(),
        2
    );
    assert_eq!(
        services
            .iter()
            .map(|service| format!("{:?}", service.lifecycle().unwrap().control()))
            .collect::<HashSet<_>>()
            .len(),
        2
    );

    let mut check = roused_command();
    check.arg("check-config").arg(&first_path);
    let output = run_to_exit(check);
    assert_success(&output);
    let stdout = stdout(&output);
    assert!(
        stdout.contains(&first_path.display().to_string()),
        "{stdout}"
    );
    assert!(stdout.to_ascii_lowercase().contains("valid"), "{stdout}");
}

#[test]
fn init_config_refuses_to_overwrite_an_existing_file() {
    let directory = tempfile::tempdir().expect("create configuration overwrite directory");
    let path = directory.path().join("roused.toml");
    let original = b"operator-owned configuration\n";
    fs::write(&path, original).expect("write existing configuration");

    let mut command = roused_command();
    command.arg("init-config").arg(&path);
    let output = run_to_exit(command);
    assert_exit_2(&output);
    assert_overwrite_diagnostic(&output);
    assert_eq!(
        fs::read(&path).expect("read preserved configuration"),
        original
    );
}

#[test]
fn check_config_uses_the_real_loader_and_exits_without_starting_the_gateway() {
    let directory = tempfile::tempdir().expect("create check-config directory");
    let path = directory.path().join("roused.toml");
    fs::write(
        &path,
        valid_configuration("127.0.0.1:18079".parse().unwrap()),
    )
    .expect("write valid configuration");

    let mut command = roused_command();
    command.arg("check-config").arg(&path);
    let output = run_to_exit(command);
    assert_success(&output);
    assert!(
        stdout(&output).to_ascii_lowercase().contains("valid"),
        "{}",
        stdout(&output)
    );
}

#[test]
fn check_config_reports_missing_malformed_and_semantically_invalid_files() {
    let directory = tempfile::tempdir().expect("create invalid configuration directory");
    let missing = directory.path().join("missing.toml");
    let malformed = directory.path().join("malformed.toml");
    let invalid = directory.path().join("invalid.toml");
    fs::write(&malformed, "listen = [\n").expect("write malformed configuration");
    fs::write(&invalid, "listen = \"127.0.0.1:8080\"\nservices = []\n")
        .expect("write semantically invalid configuration");

    for (path, expected) in [
        (&missing, "cannot read"),
        (&malformed, "invalid TOML configuration"),
        (&invalid, "invalid configuration"),
    ] {
        let mut command = roused_command();
        command.arg("check-config").arg(path);
        let output = run_to_exit(command);
        assert_exit_2(&output);
        assert!(stderr(&output).contains(expected), "{}", stderr(&output));
    }
}

#[test]
fn daemon_plist_is_escaped_and_lintable() {
    let directory = tempfile::tempdir().expect("create daemon plist directory");
    let special_directory = directory.path().join("paths & <xml> \"quoted\" 'single'");
    fs::create_dir(&special_directory).expect("create XML-special directory");
    let config_path = special_directory.join("roused.toml");
    let program_path = special_directory.join("roused");
    let label = "net.example.roused&<gateway>\"quoted\"'single'";
    let xml = gateway_daemon_plist_xml(
        label,
        &program_path,
        &config_path,
        &special_directory,
        DaemonUser {
            name: "example",
            home: &special_directory,
        },
    )
    .expect("generate daemon plist");
    let plist = directory.path().join("daemon.plist");
    fs::write(&plist, xml).expect("write daemon plist");

    assert_plist_is_valid(&plist);
    let stdout_log = special_directory.join(format!("{label}.stdout.log"));
    let stderr_log = special_directory.join(format!("{label}.stderr.log"));
    for (key, expected) in [
        ("Label", label),
        ("ProgramArguments", "2"),
        ("ProgramArguments.0", program_path.to_str().unwrap()),
        ("ProgramArguments.1", config_path.to_str().unwrap()),
        ("RunAtLoad", "true"),
        ("KeepAlive", "true"),
        ("ExitTimeOut", "30"),
        ("StandardOutPath", stdout_log.to_str().unwrap()),
        ("StandardErrorPath", stderr_log.to_str().unwrap()),
        ("UserName", "example"),
        (
            "EnvironmentVariables.HOME",
            special_directory.to_str().unwrap(),
        ),
    ] {
        assert_eq!(plist_raw(&plist, key), expected, "{key}");
    }
}

#[test]
fn cli_help_and_argument_errors_are_concise_and_use_exit_code_two() {
    for arguments in [
        vec!["--help"],
        vec!["init-config", "--help"],
        vec!["check-config", "--help"],
        vec!["service", "--help"],
        vec!["service", "install", "--help"],
    ] {
        let mut command = roused_command();
        command.args(&arguments);
        let output = run_to_exit(command);
        assert_success(&output);
        let stdout = stdout(&output).to_ascii_lowercase();
        assert!(stdout.contains("usage"), "{stdout}");
        if let Some(command_name) = arguments.first().filter(|name| !name.starts_with('-')) {
            assert!(stdout.contains(command_name), "{stdout}");
        }
    }

    let mut install_help = roused_command();
    install_help.args(["service", "install", "--help"]);
    let install_help = stdout(&run_to_exit(install_help));
    assert!(install_help.contains("--log-dir"), "{install_help}");

    let mut top_help = roused_command();
    top_help.arg("--help");
    let top_help = stdout(&run_to_exit(top_help));
    for expected in ["init-config", "check-config", "service"] {
        assert!(top_help.contains(expected), "{top_help}");
    }

    let no_arguments = run_to_exit(roused_command());
    assert_exit_2(&no_arguments);
    let no_arguments_help = stderr(&no_arguments);
    for expected in ["init-config", "check-config", "service"] {
        assert!(no_arguments_help.contains(expected), "{no_arguments_help}");
    }

    for arguments in [
        vec!["init-config"],
        vec!["init-config", "one.toml", "two.toml"],
        vec!["check-config"],
        vec!["check-config", "one.toml", "two.toml"],
        vec!["service"],
        vec!["service", "install"],
        vec!["service", "status", "--label", "../invalid"],
    ] {
        let mut command = roused_command();
        command.args(arguments);
        let output = run_to_exit(command);
        assert_exit_2(&output);
        assert!(stderr(&output).trim().len() > "roused:".len());
    }
}

#[test]
fn service_commands_report_a_gateway_that_is_not_installed() {
    let label = format!("net.test.roused.absent.{}", std::process::id());
    let mut status = roused_command();
    status.args(["service", "status", "--label", &label]);
    let status = run_to_exit(status);
    assert_eq!(status.status.code(), Some(1));
    assert!(stdout(&status).contains("not installed"));

    for action in ["uninstall", "start", "stop", "restart"] {
        let mut command = roused_command();
        command.args(["service", action, "--label", &label]);
        let output = run_to_exit(command);
        assert_exit_2(&output);
        assert!(
            stderr(&output).contains("not installed"),
            "{}",
            stderr(&output)
        );
    }
}

fn valid_configuration(listen: std::net::SocketAddr) -> String {
    format!(
        "listen = \"{listen}\"\n\n[[services]]\nhost = \"service.apps.test\"\nupstream = \"127.0.0.1:19090\"\nlaunchd_label = \"net.test.service\"\nidle_timeout_seconds = 1800\n"
    )
}

fn roused_command() -> Command {
    Command::new(env!("CARGO_BIN_EXE_roused"))
}

fn run_to_exit(mut command: Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start roused command");
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    loop {
        if child.try_wait().expect("poll roused command").is_some() {
            return child.wait_with_output().expect("collect roused output");
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let output = child.wait_with_output().expect("collect timed-out output");
            panic!(
                "roused command did not exit in time\nstdout: {}\nstderr: {}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "command failed with {}\nstdout: {}\nstderr: {}",
        output.status,
        stdout(output),
        stderr(output)
    );
}

fn assert_exit_2(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(2),
        "unexpected status {}\nstdout: {}\nstderr: {}",
        output.status,
        stdout(output),
        stderr(output)
    );
    assert!(stderr(output).starts_with("roused:"), "{}", stderr(output));
}

fn assert_overwrite_diagnostic(output: &Output) {
    let diagnostic = stderr(output).to_ascii_lowercase();
    assert!(
        diagnostic.contains("exist") || diagnostic.contains("overwrite"),
        "{diagnostic}"
    );
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn plist_raw(path: &Path, key: &str) -> String {
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-n", "-o", "-"])
        .arg(path)
        .output()
        .expect("extract plist value");
    assert!(
        output.status.success(),
        "cannot extract {key} from {}: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("plist value is UTF-8")
}

fn assert_plist_is_valid(path: &Path) {
    let output = Command::new("/usr/bin/plutil")
        .arg("-lint")
        .arg(path)
        .output()
        .expect("run plutil");
    assert!(
        output.status.success(),
        "{} is not a valid plist: {}",
        path.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}
