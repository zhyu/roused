use http::uri::Authority;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

const DEFAULT_IDLE_TIMEOUT_SECONDS: u64 = 1_800;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    listen: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tls: Option<RawTls>,
    services: Vec<RawService>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawTls {
    listen: String,
    cert: String,
    key: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawService {
    host: String,
    upstream: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    managed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rewrite_https_origin: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    launchd_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    stop_command: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_timeout_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    can_stop_command: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct Config {
    listen: SocketAddr,
    tls: Option<TlsConfig>,
    services: BTreeMap<String, ServiceConfig>,
}

#[derive(Debug)]
pub struct TlsConfig {
    listen: SocketAddr,
    cert: PathBuf,
    key: PathBuf,
}

#[derive(Debug)]
pub struct ServiceConfig {
    host: String,
    upstream: SocketAddr,
    rewrite_https_origin: bool,
    lifecycle: Option<LifecycleConfig>,
}

/// The commands behind a managed service's start and stop.
#[derive(Debug, Eq, PartialEq)]
pub enum ControlConfig {
    Launchd {
        label: String,
    },
    Commands {
        start: Vec<String>,
        stop: Vec<String>,
    },
}

/// When and how Roused starts and stops a managed service.
#[derive(Debug)]
pub struct LifecycleConfig {
    control: ControlConfig,
    idle_timeout_seconds: u64,
    can_stop_command: Option<Vec<String>>,
}

impl Config {
    pub fn starter_toml() -> Result<String, toml::ser::Error> {
        let starter = RawConfig {
            listen: "0.0.0.0:8080".into(),
            tls: None,
            services: vec![
                RawService {
                    host: "first-service.apps.home.arpa".into(),
                    upstream: "127.0.0.1:9001".into(),
                    managed: None,
                    rewrite_https_origin: None,
                    launchd_label: Some("net.example.first-service".into()),
                    start_command: None,
                    stop_command: None,
                    idle_timeout_seconds: Some(DEFAULT_IDLE_TIMEOUT_SECONDS),
                    can_stop_command: None,
                },
                RawService {
                    host: "second-service.apps.home.arpa".into(),
                    upstream: "127.0.0.1:9002".into(),
                    managed: None,
                    rewrite_https_origin: None,
                    launchd_label: Some("net.example.second-service".into()),
                    start_command: None,
                    stop_command: None,
                    idle_timeout_seconds: Some(DEFAULT_IDLE_TIMEOUT_SECONDS),
                    can_stop_command: None,
                },
            ],
        };
        toml::to_string_pretty(&starter)
    }

    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let input = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml(&input)
    }

    pub fn from_toml(input: &str) -> Result<Self, ConfigError> {
        let raw: RawConfig = toml::from_str(input).map_err(ConfigError::Parse)?;
        let listen = raw.listen.parse::<SocketAddr>().map_err(|_| {
            ConfigError::Invalid("listen must be a literal IP socket address".into())
        })?;
        validate_listener(listen, "listen")?;

        let tls = raw
            .tls
            .map(|raw_tls| {
                let tls_listen = raw_tls.listen.parse::<SocketAddr>().map_err(|_| {
                    ConfigError::Invalid("tls.listen must be a literal IP socket address".into())
                })?;
                validate_listener(tls_listen, "tls.listen")?;
                if tls_listen.port() == listen.port() {
                    return Err(ConfigError::Invalid(
                        "tls.listen must use a different port from listen".into(),
                    ));
                }

                let cert = PathBuf::from(raw_tls.cert);
                if !cert.is_absolute() {
                    return Err(ConfigError::Invalid(
                        "tls.cert must be an absolute path".into(),
                    ));
                }
                let key = PathBuf::from(raw_tls.key);
                if !key.is_absolute() {
                    return Err(ConfigError::Invalid(
                        "tls.key must be an absolute path".into(),
                    ));
                }

                Ok(TlsConfig {
                    listen: tls_listen,
                    cert,
                    key,
                })
            })
            .transpose()?;

        if raw.services.is_empty() {
            return Err(ConfigError::Invalid(
                "at least one service must be configured".into(),
            ));
        }

        let mut services = BTreeMap::new();
        let mut labels = HashSet::new();
        let mut upstreams = HashSet::new();

        for (index, raw_service) in raw.services.into_iter().enumerate() {
            let service_number = index + 1;
            let host = normalize_config_host(&raw_service.host).ok_or_else(|| {
                ConfigError::Invalid(format!(
                    "service {service_number} host must be an ASCII DNS hostname without a port"
                ))
            })?;

            let upstream = raw_service.upstream.parse::<SocketAddr>().map_err(|_| {
                ConfigError::Invalid(format!(
                    "service {service_number} upstream must be a literal IP socket address"
                ))
            })?;
            if !upstream.ip().is_loopback() || upstream.port() == 0 {
                return Err(ConfigError::Invalid(format!(
                    "service {service_number} upstream must be a loopback address with a nonzero port"
                )));
            }

            let rewrite_https_origin = raw_service.rewrite_https_origin.unwrap_or(false);
            let lifecycle = parse_lifecycle(raw_service, service_number)?;

            if services.contains_key(&host) {
                return Err(ConfigError::Invalid(format!(
                    "service {service_number} duplicates normalized host {host}"
                )));
            }
            if let Some(LifecycleConfig {
                control: ControlConfig::Launchd { label },
                ..
            }) = &lifecycle
                && !labels.insert(label.clone())
            {
                return Err(ConfigError::Invalid(format!(
                    "service {service_number} duplicates a launchd_label"
                )));
            }
            if !upstreams.insert(upstream) {
                return Err(ConfigError::Invalid(format!(
                    "service {service_number} duplicates an upstream"
                )));
            }

            services.insert(
                host.clone(),
                ServiceConfig {
                    host,
                    upstream,
                    rewrite_https_origin,
                    lifecycle,
                },
            );
        }

        Ok(Self {
            listen,
            tls,
            services,
        })
    }

    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    pub fn tls(&self) -> Option<&TlsConfig> {
        self.tls.as_ref()
    }

    pub fn services(&self) -> impl Iterator<Item = &ServiceConfig> {
        self.services.values()
    }

    pub fn service_for_request_host(&self, host: &str) -> Option<&ServiceConfig> {
        let host = normalize_request_host(host, self.listen.port())?;
        self.services.get(&host)
    }
}

impl TlsConfig {
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    pub fn cert(&self) -> &Path {
        &self.cert
    }

    pub fn key(&self) -> &Path {
        &self.key
    }
}

impl ServiceConfig {
    pub fn host(&self) -> &str {
        &self.host
    }

    pub fn upstream(&self) -> SocketAddr {
        self.upstream
    }

    /// Whether a same-origin `https` `Origin` is sent upstream as `http`.
    pub fn rewrite_https_origin(&self) -> bool {
        self.rewrite_https_origin
    }

    /// Returns `None` for a proxy-only service (`managed = false`).
    pub fn lifecycle(&self) -> Option<&LifecycleConfig> {
        self.lifecycle.as_ref()
    }
}

impl LifecycleConfig {
    pub fn control(&self) -> &ControlConfig {
        &self.control
    }

    pub fn idle_timeout_seconds(&self) -> u64 {
        self.idle_timeout_seconds
    }

    pub fn can_stop_command(&self) -> Option<&[String]> {
        self.can_stop_command.as_deref()
    }
}

fn parse_lifecycle(
    raw: RawService,
    service_number: usize,
) -> Result<Option<LifecycleConfig>, ConfigError> {
    let invalid =
        |message: &str| ConfigError::Invalid(format!("service {service_number} {message}"));

    if raw.managed == Some(false) {
        for (field, present) in [
            ("launchd_label", raw.launchd_label.is_some()),
            ("start_command", raw.start_command.is_some()),
            ("stop_command", raw.stop_command.is_some()),
            ("idle_timeout_seconds", raw.idle_timeout_seconds.is_some()),
            ("can_stop_command", raw.can_stop_command.is_some()),
        ] {
            if present {
                return Err(invalid(&format!(
                    "{field} cannot be used with managed = false"
                )));
            }
        }
        return Ok(None);
    }

    let control = match (raw.launchd_label, raw.start_command, raw.stop_command) {
        (Some(label), None, None) => {
            if !valid_launchd_label(&label) {
                return Err(invalid("launchd_label is invalid"));
            }
            ControlConfig::Launchd { label }
        }
        (None, Some(start), Some(stop)) => {
            validate_command(&start, "start_command", service_number)?;
            validate_command(&stop, "stop_command", service_number)?;
            ControlConfig::Commands { start, stop }
        }
        (None, None, None) => {
            return Err(invalid(
                "must set launchd_label, start_command with stop_command, or managed = false",
            ));
        }
        (Some(_), _, _) => {
            return Err(invalid(
                "launchd_label cannot be combined with start_command or stop_command",
            ));
        }
        (None, _, _) => {
            return Err(invalid(
                "start_command and stop_command must be set together",
            ));
        }
    };
    let idle_timeout_seconds = raw
        .idle_timeout_seconds
        .unwrap_or(DEFAULT_IDLE_TIMEOUT_SECONDS);
    if idle_timeout_seconds == 0 {
        return Err(invalid("idle_timeout_seconds must be greater than zero"));
    }
    if let Some(command) = &raw.can_stop_command {
        validate_command(command, "can_stop_command", service_number)?;
    }

    Ok(Some(LifecycleConfig {
        control,
        idle_timeout_seconds,
        can_stop_command: raw.can_stop_command,
    }))
}

fn validate_command(
    command: &[String],
    field: &str,
    service_number: usize,
) -> Result<(), ConfigError> {
    let Some(executable) = command.first() else {
        return Err(ConfigError::Invalid(format!(
            "service {service_number} {field} must not be empty"
        )));
    };
    if !Path::new(executable).is_absolute() {
        return Err(ConfigError::Invalid(format!(
            "service {service_number} {field} executable must be an absolute path"
        )));
    }
    Ok(())
}

fn validate_listener(address: SocketAddr, field: &'static str) -> Result<(), ConfigError> {
    if address.port() == 0 {
        return Err(ConfigError::Invalid(format!(
            "{field} must use a fixed nonzero port"
        )));
    }

    // macOS permits an unprivileged bind below 1024 only on a wildcard
    // address. A specific interface still requires root, which Roused does not
    // use, so reject it before attempting to listen.
    if address.port() < 1_024 && !address.ip().is_unspecified() {
        return Err(ConfigError::Invalid(format!(
            "{field} below 1024 requires a wildcard bind address (0.0.0.0 or ::) on macOS"
        )));
    }

    Ok(())
}

pub(crate) fn valid_launchd_label(label: &str) -> bool {
    !label.is_empty()
        && label.chars().all(|character| {
            character != '/' && !character.is_control() && !character.is_whitespace()
        })
}

fn normalize_config_host(host: &str) -> Option<String> {
    normalize_authority(host, None)
}

pub(crate) fn normalize_request_host(host: &str, listener_port: u16) -> Option<String> {
    normalize_authority(host, Some(listener_port))
}

fn normalize_authority(authority: &str, allowed_port: Option<u16>) -> Option<String> {
    if authority.is_empty() || !authority.is_ascii() || authority.contains('@') {
        return None;
    }

    let raw_authority = authority;
    let authority = raw_authority.parse::<Authority>().ok()?;
    if raw_authority.ends_with(':') {
        return None;
    }
    let port = match authority.port() {
        Some(port) => Some(port.as_str().parse::<u16>().ok()?),
        None if raw_authority.contains(':') => return None,
        None => None,
    };
    match (port, allowed_port) {
        (Some(actual), Some(expected)) if actual == expected => {}
        (Some(_), _) => return None,
        (None, _) => {}
    }

    normalize_dns_name(authority.host())
}

fn normalize_dns_name(host: &str) -> Option<String> {
    let host = host.strip_suffix('.').unwrap_or(host);
    if host.is_empty() || host.len() > 253 || !host.is_ascii() || host.parse::<IpAddr>().is_ok() {
        return None;
    }

    let valid = host.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    });
    valid.then(|| host.to_ascii_lowercase())
}

#[derive(Debug)]
pub enum ConfigError {
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    Parse(toml::de::Error),
    Invalid(String),
}

impl Display for ConfigError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => {
                write!(formatter, "cannot read {}: {source}", path.display())
            }
            Self::Parse(source) => write!(formatter, "invalid TOML configuration: {source}"),
            Self::Invalid(message) => write!(formatter, "invalid configuration: {message}"),
        }
    }
}

impl Error for ConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read { source, .. } => Some(source),
            Self::Parse(source) => Some(source),
            Self::Invalid(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = r#"
listen = "127.0.0.1:8080"

[[services]]
host = "Alpha.Apps.Test."
upstream = "127.0.0.1:9001"
launchd_label = "net.test.alpha"
"#;

    const VALID_TLS: &str = r#"
listen = "127.0.0.1:8080"

[tls]
listen = "127.0.0.1:8443"
cert = "/tmp/roused-test.crt"
key = "/tmp/roused-test.key"

[[services]]
host = "alpha.apps.test"
upstream = "127.0.0.1:9001"
launchd_label = "net.test.alpha"
"#;

    fn launchd(label: &str) -> ControlConfig {
        ControlConfig::Launchd {
            label: label.to_owned(),
        }
    }

    fn error(input: &str) -> String {
        Config::from_toml(input).unwrap_err().to_string()
    }

    #[test]
    fn parses_defaults_and_lifecycle_fields_without_using_them() {
        let config = Config::from_toml(VALID).unwrap();
        let service = config.services().next().unwrap();
        assert_eq!(config.listen(), "127.0.0.1:8080".parse().unwrap());
        assert_eq!(service.host(), "alpha.apps.test");
        assert_eq!(service.upstream(), "127.0.0.1:9001".parse().unwrap());
        let lifecycle = service.lifecycle().expect("managed service");
        assert_eq!(lifecycle.control(), &launchd("net.test.alpha"));
        assert_eq!(lifecycle.idle_timeout_seconds(), 1_800);
        assert!(lifecycle.can_stop_command().is_none());
    }

    #[test]
    fn parses_optional_tls_listener() {
        let config = Config::from_toml(VALID_TLS).unwrap();
        let tls = config.tls().expect("TLS section");
        assert_eq!(tls.listen(), "127.0.0.1:8443".parse().unwrap());
        assert_eq!(tls.cert(), Path::new("/tmp/roused-test.crt"));
        assert_eq!(tls.key(), Path::new("/tmp/roused-test.key"));
        assert!(Config::from_toml(VALID).unwrap().tls().is_none());
    }

    #[test]
    fn rejects_invalid_tls_paths_ports_and_fields() {
        for (from, to) in [
            ("/tmp/roused-test.crt", "relative.crt"),
            ("/tmp/roused-test.key", "relative.key"),
        ] {
            assert!(
                error(&VALID_TLS.replace(from, to)).contains("tls."),
                "expected TLS path rejection for {to}"
            );
        }
        assert!(
            error(&VALID_TLS.replace("127.0.0.1:8443", "127.0.0.1:8080"))
                .contains("different port")
        );
        assert!(
            error(&VALID_TLS.replace("[tls]\n", "[tls]\nextra = true\n")).contains("unknown field")
        );
        assert!(
            error(&VALID_TLS.replace("key =", "extra = true\nkey =")).contains("unknown field")
        );
    }

    #[test]
    fn starter_toml_is_deterministic_and_round_trips_with_two_services() {
        let first = Config::starter_toml().unwrap();
        let second = Config::starter_toml().unwrap();
        assert_eq!(first, second);
        assert_eq!(first.matches("[[services]]").count(), 2);
        assert!(!first.contains("[tls]"));

        let config = Config::from_toml(&first).unwrap();
        let services = config.services().collect::<Vec<_>>();
        assert_eq!(services.len(), 2);
        assert_eq!(services[0].host(), "first-service.apps.home.arpa");
        assert_eq!(services[0].upstream(), "127.0.0.1:9001".parse().unwrap());
        assert_eq!(
            services[0].lifecycle().unwrap().control(),
            &launchd("net.example.first-service")
        );
        assert_eq!(services[1].host(), "second-service.apps.home.arpa");
        assert_eq!(services[1].upstream(), "127.0.0.1:9002".parse().unwrap());
        assert_eq!(
            services[1].lifecycle().unwrap().control(),
            &launchd("net.example.second-service")
        );
    }

    #[test]
    fn parses_explicit_lifecycle_fields_as_opaque_configuration() {
        let input = VALID.replace(
            "launchd_label = \"net.test.alpha\"",
            "launchd_label = \"net.test.alpha\"\nidle_timeout_seconds = 42\ncan_stop_command = [\"/opt/test/check\", \"\"]",
        );
        let config = Config::from_toml(&input).unwrap();
        let lifecycle = config.services().next().unwrap().lifecycle().unwrap();
        assert_eq!(lifecycle.idle_timeout_seconds(), 42);
        assert_eq!(
            lifecycle.can_stop_command().unwrap(),
            ["/opt/test/check", ""]
        );
    }

    #[test]
    fn parses_proxy_only_service_without_lifecycle() {
        let proxy_only = VALID.replace("launchd_label = \"net.test.alpha\"", "managed = false");
        let config = Config::from_toml(&proxy_only).unwrap();
        assert!(config.services().next().unwrap().lifecycle().is_none());

        let explicit = VALID.replace("launchd_label", "managed = true\nlaunchd_label");
        let config = Config::from_toml(&explicit).unwrap();
        assert!(config.services().next().unwrap().lifecycle().is_some());
    }

    #[test]
    fn parses_command_service_with_literal_argv() {
        let config = Config::from_toml(&VALID.replace(
            "launchd_label = \"net.test.alpha\"",
            "start_command = [\"/opt/test/cli\", \"$(start)\"]\nstop_command = [\"/opt/test/cli\", \"stop\"]",
        ))
        .unwrap();
        let lifecycle = config.services().next().unwrap().lifecycle().unwrap();
        assert_eq!(
            lifecycle.control(),
            &ControlConfig::Commands {
                start: vec!["/opt/test/cli".to_owned(), "$(start)".to_owned()],
                stop: vec!["/opt/test/cli".to_owned(), "stop".to_owned()],
            }
        );
        assert_eq!(lifecycle.idle_timeout_seconds(), 1_800);
    }

    #[test]
    fn rejects_incomplete_conflicting_or_invalid_commands() {
        let start = "start_command = [\"/opt/test/cli\"]";
        let stop = "stop_command = [\"/opt/test/cli\"]";
        let label = "launchd_label = \"net.test.alpha\"";
        for (replacement, expected) in [
            (start.to_owned(), "must be set together"),
            (stop.to_owned(), "must be set together"),
            (format!("{label}\n{start}\n{stop}"), "cannot be combined"),
            (format!("{label}\n{stop}"), "cannot be combined"),
            (
                format!("start_command = []\n{stop}"),
                "start_command must not be empty",
            ),
            (
                format!("{start}\nstop_command = [\"cli\"]"),
                "stop_command executable must be an absolute path",
            ),
        ] {
            let message = error(&VALID.replace(label, &replacement));
            assert!(message.contains(expected), "{message}");
        }
    }

    #[test]
    fn origin_rewrite_is_opt_in_and_independent_of_management() {
        let config = Config::from_toml(VALID).unwrap();
        assert!(!config.services().next().unwrap().rewrite_https_origin());

        for management in ["launchd_label = \"net.test.alpha\"", "managed = false"] {
            let config = Config::from_toml(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                &format!("{management}\nrewrite_https_origin = true"),
            ))
            .unwrap();
            assert!(config.services().next().unwrap().rewrite_https_origin());
        }
    }

    #[test]
    fn rejects_missing_or_conflicting_management() {
        for replacement in ["", "managed = true"] {
            assert!(
                error(&VALID.replace("launchd_label = \"net.test.alpha\"", replacement))
                    .contains("must set launchd_label")
            );
        }
        for field in [
            "launchd_label = \"net.test.alpha\"",
            "start_command = [\"/opt/test/cli\"]",
            "stop_command = [\"/opt/test/cli\"]",
            "idle_timeout_seconds = 42",
            "can_stop_command = [\"/opt/test/check\"]",
        ] {
            let message = error(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                &format!("managed = false\n{field}"),
            ));
            assert!(message.contains("managed = false"), "{message}");
            assert!(message.contains(field.split(' ').next().unwrap()));
        }
    }

    #[test]
    fn rejects_unknown_fields_at_both_levels() {
        assert!(
            error(&VALID.replace("listen =", "extra = true\nlisten =")).contains("unknown field")
        );
        assert!(error(&VALID.replace("host =", "extra = true\nhost =")).contains("unknown field"));
    }

    #[test]
    fn rejects_malformed_or_nonloopback_addresses() {
        assert!(error(&VALID.replace("127.0.0.1:8080", "localhost:8080")).contains("listen"));
        assert!(error(&VALID.replace("127.0.0.1:8080", "127.0.0.1:0")).contains("nonzero port"));
        for listen in ["127.0.0.1:80", "127.0.0.1:443", "[::1]:443"] {
            assert!(error(&VALID.replace("127.0.0.1:8080", listen)).contains("wildcard"));
        }
        for upstream in [
            "localhost:9001",
            "0.0.0.0:9001",
            "192.0.2.1:9001",
            "127.0.0.1:0",
        ] {
            assert!(error(&VALID.replace("127.0.0.1:9001", upstream)).contains("upstream"));
        }
        assert!(Config::from_toml(&VALID.replace("127.0.0.1:9001", "[::1]:9001")).is_ok());
    }

    #[test]
    fn allows_privileged_ports_only_on_a_wildcard_address() {
        for listen in ["0.0.0.0:80", "0.0.0.0:443", "[::]:80", "[::]:443"] {
            let config = Config::from_toml(&VALID.replace("127.0.0.1:8080", listen)).unwrap();
            assert_eq!(config.listen(), listen.parse::<SocketAddr>().unwrap());
        }

        let tls = VALID_TLS
            .replace("127.0.0.1:8080", "0.0.0.0:80")
            .replace("127.0.0.1:8443", "0.0.0.0:443");
        let config = Config::from_toml(&tls).unwrap();
        assert_eq!(config.listen(), "0.0.0.0:80".parse::<SocketAddr>().unwrap());
        assert_eq!(
            config.tls().unwrap().listen(),
            "0.0.0.0:443".parse::<SocketAddr>().unwrap()
        );

        assert!(error(&VALID_TLS.replace("127.0.0.1:8443", "127.0.0.1:443")).contains("wildcard"));
    }

    #[test]
    fn rejects_every_named_duplicate() {
        let second = r#"
[[services]]
host = "beta.apps.test"
upstream = "127.0.0.1:9002"
launchd_label = "net.test.beta"
"#;
        assert!(
            error(&format!(
                "{VALID}{}",
                second.replace("beta.apps.test", "ALPHA.APPS.TEST")
            ))
            .contains("host")
        );
        assert!(
            error(&format!(
                "{VALID}{}",
                second.replace("net.test.beta", "net.test.alpha")
            ))
            .contains("launchd_label")
        );
        assert!(
            error(&format!(
                "{VALID}{}",
                second.replace("127.0.0.1:9002", "127.0.0.1:9001")
            ))
            .contains("upstream")
        );
    }

    #[test]
    fn rejects_invalid_lifecycle_values() {
        assert!(
            error(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                "launchd_label = \"bad/label\""
            ))
            .contains("launchd_label")
        );
        assert!(
            error(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                "launchd_label = \"bad label\""
            ))
            .contains("launchd_label")
        );
        assert!(
            error(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                "launchd_label = \"net.test.alpha\"\nidle_timeout_seconds = 0"
            ))
            .contains("idle_timeout")
        );
        assert!(
            error(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                "launchd_label = \"net.test.alpha\"\ncan_stop_command = []"
            ))
            .contains("must not be empty")
        );
        assert!(
            error(&VALID.replace(
                "launchd_label = \"net.test.alpha\"",
                "launchd_label = \"net.test.alpha\"\ncan_stop_command = [\"relative\"]"
            ))
            .contains("absolute path")
        );
    }

    #[test]
    fn normalizes_only_supported_request_hosts() {
        for host in [
            "ALPHA.APPS.TEST",
            "alpha.apps.test.",
            "AlPhA.Apps.Test:8080",
            "AlPhA.Apps.Test.:8080",
        ] {
            assert_eq!(
                normalize_request_host(host, 8080).as_deref(),
                Some("alpha.apps.test")
            );
        }
        for host in [
            "alpha.apps.test:8081",
            "alpha.apps.test:",
            "alpha.apps.test:99999",
            "user@alpha.apps.test",
            "alpha..apps.test",
            "127.0.0.1",
            "[::1]:8080",
            "alpha_apps.test",
            "álpha.apps.test",
        ] {
            assert!(normalize_request_host(host, 8080).is_none(), "{host}");
        }
    }

    #[test]
    fn validation_is_atomic_when_a_later_service_is_invalid() {
        let input = format!(
            "{VALID}\n[[services]]\nhost = \"beta.apps.test\"\nupstream = \"203.0.113.8:9002\"\nlaunchd_label = \"net.test.beta\"\n"
        );
        assert!(Config::from_toml(&input).is_err());
    }
}
