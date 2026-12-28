# Roused MVP design

Date fixed: 2026-07-18

Optional TLS listener added: 2026-10-21.

Proxy-only services and start/stop commands added: 2026-12-28.

Optional same-origin `Origin` rewrite added: 2026-12-28.

Optional LaunchDaemon gateway added: 2026-12-28.

## Product contract

Roused is an HTTP-aware activation proxy for native services on one macOS home
server. A request to a configured hostname will eventually:

1. reach a small always-available gateway;
2. wake an already-bootstrapped current-user LaunchAgent if its loopback port
   is unavailable;
3. receive a temporary loading response during startup;
4. be proxied once the target accepts TCP connections; and
5. allow the target to receive SIGTERM after the service is idle and an
   optional external command says stopping is safe; and
6. make one bounded, conservative cleanup pass over quiescent configured
   targets when the gateway deliberately terminates.

The three implementation milestones intentionally build this vertical slice
in order. Milestone 1 is only the proxy for already-running fixtures.

## Fixed technology decision

Use one direct implementation against exactly Pingora 0.8.1:

```toml
pingora = { version = "=0.8.1", default-features = false, features = ["proxy", "rustls"] }
```

Commit `Cargo.lock`. Do not build a proxy-engine abstraction or maintain a
parallel Hyper implementation. The completed macOS spike passed ordinary
HTTP, streaming responses, client aborts, and a WebSocket echo/lifetime check.
Pingora also passed the local SSE experiment, but an upstream macOS SSE report
remains open; SSE is therefore not supported or investigated by this MVP.

The gateway exposes configurable HTTP/1.1 from an unprivileged process, run as
either a LaunchDaemon with `UserName` or a current-user LaunchAgent. A port below 1024 is accepted only on a wildcard address, which
macOS permits without root; binding a specific interface still requires root
and is rejected before listening. TLS termination is
optional and uses one operator-supplied certificate/key pair loaded at startup;
Roused has no ACME client, certificate management, SNI certificate selection,
or hot reload. HTTP/2 and HTTP/3 are not enabled. On the plain listener, a raw
TCP connection whose initial bytes identify a TLS ClientHello is closed without
an HTTP response or TLS alert. It must not enter routing, wake a target, contact
an upstream, or log the ClientHello. This is a wrong-protocol rejection, not TLS
support.

## Configuration contract

Configuration is static TOML and is validated atomically before the listener
starts. Optional TLS certificate material is parsed and matched before either
listener binds. The target shape is:

```toml
listen = "0.0.0.0:8080"

[tls]
listen = "0.0.0.0:8443"
cert = "/absolute/path/to/fullchain.pem"
key = "/absolute/path/to/privkey.pem"

[[services]]
host = "aria2.apps.home.arpa"
upstream = "127.0.0.1:6800"
launchd_label = "net.example.aria2"
idle_timeout_seconds = 1800
can_stop_command = ["/absolute/path/to/aria2-can-stop"]

[[services]]
host = "always-on.apps.home.arpa"
upstream = "127.0.0.1:9003"
managed = false

[[services]]
host = "desktop.apps.home.arpa"
upstream = "127.0.0.1:9004"
start_command = ["/absolute/path/to/cli", "start"]
stop_command = ["/absolute/path/to/cli", "stop"]
```

`can_stop_command` is optional and the idle timeout defaults to 1,800 seconds.
`[tls]` is optional. When present, it requires a literal IP socket on a
different port from `listen`, plus absolute certificate and key paths. A port
below 1024 requires a wildcard address on both listeners. Roused validates
that the PEM certificate chain and private key parse and match before binding
either listener. It does not validate certificate
hostnames against configured services, and it does not support more than one
certificate/key pair.

Reject unknown keys, duplicate normalized hosts, duplicate labels or
upstreams, non-loopback upstreams, invalid launchd labels, zero idle timeouts,
an empty command or non-absolute command executable, and invalid or incomplete
TLS configuration. One managed service entry represents one host, launchd job
or command pair, and upstream; aliases are not supported.

A service uses exactly one of `launchd_label`, `start_command` together with
`stop_command`, or `managed = false`. Reject an entry with none or a mixture.

`managed = false` declares a proxy-only service. It has no lifecycle: Roused
never wakes, idles, checks, or stops it, including during gateway shutdown.
Reject any lifecycle field on such an entry. Its requests use the same
readiness connect and proxy path; while the upstream is unavailable they
receive `502` with `Cache-Control: no-store` and body `upstream unavailable\n`,
never the loading response.

The lifecycle fields are parsed in Milestone 1 so the configuration format is
stable, but they must not trigger launchd or idle behavior until their named
milestones.

## CLI and local setup contract

The runtime interface remains the positional invocation
`roused <config.toml>`. There is no required `run` subcommand. Roused also owns
three setup commands and the `service` group described in the next section:

- `roused init-config OUTPUT` deterministically constructs starter
  values through the schema-bearing Rust configuration types and serializes
  them with TOML. The generator must explicitly initialize every schema field
  so a schema change requires reviewing the starter. It emits two distinct,
  valid service entries and does not read a bundled, checked-in, or handwritten
  TOML template.
- `roused check-config CONFIG` reads and validates through exactly the
  same parser and semantic validation as runtime startup. It does not bind a
  listener, start Pingora, inspect launchd, or otherwise change system state.
- `roused init-gateway-plist --label LABEL --config CONFIG --output OUTPUT
  [--log-dir DIRECTORY] [--program PROGRAM]`
  generates the gateway LaunchAgent described below. The label, configuration
  path, and output path are required; the log directory and program path are
  optional.

Both generators create only a new output and refuse to overwrite an existing
file. The configuration generator prints a concise next step. Configuration
checking prints a concise confirmation on success. Missing files, malformed or
semantically invalid configuration, and argument errors produce a useful
`roused: ...` diagnostic and exit with status 2. Each command provides concise
usage through `--help`.

For gateway plist generation, `--config`, `--output`, and an explicit
`--log-dir` or `--program` must be lexically absolute. When `--log-dir` is
omitted, Roused reads `HOME` from its command environment and selects
`$HOME/Library/Logs`. An unavailable or non-absolute `HOME`, or a missing or
non-directory default, produces a useful diagnostic, and the operator may
select another existing directory explicitly. The selected log directory must
exist and be a directory. Explicit program-path spelling is preserved so an
operator can deliberately select a stable executable symlink. When `--program`
is omitted, Roused derives an absolute path from its current executable. The
configuration is validated through the normal loader before the output is
created.

The plist is generated as structured, correctly escaped XML and contains the
selected validated launchd `Label`, `ProgramArguments` consisting of the
absolute program path followed by the absolute configuration path,
`StandardOutPath` set to `<log-dir>/<label>.stdout.log`, `StandardErrorPath`
set to `<log-dir>/<label>.stderr.log`, `RunAtLoad=true`, and `KeepAlive=true`.
Label-derived names prevent separately labeled gateway instances from sharing
logs. This generator is the single source of truth for the Roused gateway
plist; setup does not depend on a static packaged copy. Generation creates
only the plist: it does not create log directories or files, probe directory
writability, rotate or cap logs, install or bootstrap the plist, invoke
`launchctl`, or generate, inspect, edit, or repair any target-service plist.
Launchd creates missing log files when it starts the job, so the selected
directory must be writable before bootstrapping.

## Gateway LaunchDaemon contract

A LaunchAgent in `gui/$UID` cannot run until its user logs in at the GUI.
`roused service` therefore manages the gateway as a LaunchDaemon, which starts
at boot once the data volume is unlocked:

- `install --config CONFIG [--user USER] [--log-dir DIRECTORY] [--program PROGRAM]`
- `uninstall`, `start`, `stop`, `restart`, and `status`

Every command accepts `--label` and defaults to `io.github.zhyu.roused`.
`install`, `uninstall`, `start`, and `stop` require root. `restart` and
`status` do not.

The daemon always runs as a regular user. `--user` defaults to `SUDO_USER`, and
root is rejected: the configuration and executable are user-writable, so a root
gateway would give that user's processes root. The plist is the gateway plist
plus `UserName` and an explicit `HOME`, owned by root with mode 0644.

`install` validates the configuration by running the selected program as the
target user. It refuses versioned Homebrew `Cellar` paths, an existing daemon,
and a loaded or installed LaunchAgent with the same label for that user, because
both gateways would compete for the same listeners. It removes the plist again
if launchd refuses to load it. The generated plist carries a marker comment;
the other commands refuse a plist without it.

`restart` validates the configuration, sends `SIGTERM` to the gateway process,
and lets `KeepAlive` replace it. The gateway's own user can therefore restart it
unattended, for example after renewing a certificate. `install`, `start`, and
`restart` succeed only after the process has stayed up for two seconds.
`status` exits with status 1 when the gateway is not running.

These commands are Roused's only system-domain operations. The running gateway
still controls launchd targets only in `gui/$UID`. That domain does not exist before the user
logs in, so until then a stopped target cannot be woken and requests receive the
loading response; a target that is already listening is proxied normally.

## Routing and proxy semantics

Only a successfully parsed HTTP/1.1 request enters proxy semantics. On the
plain listener, TLS ClientHello rejection happens at the connection boundary
before a proxy context exists, so it cannot affect request activity or
lifecycle state. The optional TLS listener terminates HTTPS and then enters the
same proxy path.

Route by the configured DNS host after ASCII case folding and removal of one
optional port equal to the local listener port and a terminal dot. The local
port comes from the accepted socket, not from a single global listen setting,
so a plain listener and a TLS listener can coexist. Preserve the request's
original `Host` value upstream, including a non-default port. All upstreams are
static loopback HTTP addresses. Unknown hosts receive one deterministic
documented response.

The transparency contract is semantic HTTP transparency, not byte-for-byte
wire identity:

- preserve request method, URI, query, origin-facing `Authorization`, `Cookie`,
  original `Host`, other end-to-end fields, and streaming body;
- preserve upstream status, `WWW-Authenticate`, `Authentication-Info`,
  repeated `Set-Cookie` fields, `Location`, other end-to-end fields, and
  streaming body;
- remove `Proxy-Authorization`, because it authenticates to an intermediary;
- for ordinary HTTP, remove `Connection`, every field it names,
  `Proxy-Connection`, `Keep-Alive`, `Proxy-Authenticate`, `TE`, `Trailer`,
  `Transfer-Encoding`, and `Upgrade`, allowing Pingora to regenerate framing;
- for a valid WebSocket upgrade, retain the `Connection` and `Upgrade` fields
  required by Pingora's native upgrade path; and
- configure and regression-test exactly one total upstream attempt so a POST
  or JSON-RPC call is never submitted twice.

### TLS and forwarding headers

Forwarding fields are connection metadata, not end-to-end client data. Remove
any inbound `Forwarded`, `X-Forwarded-For`, `X-Forwarded-Host`,
`X-Forwarded-Port`, `X-Forwarded-Prefix`, `X-Forwarded-Proto`, and `X-Real-IP`
fields before proxying.

On a TLS listener, synthesize:

- `X-Forwarded-Proto: https`;
- `X-Forwarded-For` and `X-Real-IP` from the accepted socket peer;
- `X-Forwarded-Host` from the original `Host`; and
- `X-Forwarded-Port` from the local listener port.

On the plain listener, do not synthesize those fields. In particular, never
claim `https` for a plaintext connection. Do not synthesize `Forwarded` or
`X-Forwarded-Prefix`.

### Origin

`Origin` is end-to-end and forwarded unchanged by default. A service may set
`rewrite_https_origin = true` when its upstream accepts only its own plaintext
origin. Then, on the TLS listener only, a single `Origin` field that equals
`https://` plus the request's `Host`, compared case-insensitively, is sent with
the `http` scheme. Forward every other value unchanged, including foreign
origins, `null`, and repeated fields: the rewrite must never make a cross-origin
request look same-origin. The option is independent of lifecycle management.

The gateway has no authentication layer of its own. Basic, Bearer, cookie, and
body-token authentication belong to the upstream and must pass through. Never
log request or response headers at supported INFO logging. Pingora dependency
DEBUG/TRACE may expose headers and must not be enabled with real credentials.

Plain HTTP leaves credentials unencrypted on the LAN. TLS protects transport
only. Preserve `Secure` cookie attributes rather than weakening or rewriting
them; services requiring HTTPS must be used through the TLS listener.

## WebSocket contract

Use Pingora's native WebSocket path. For a successful upgrade, remove the
ordinary downstream read timeout so an otherwise idle connection survives
longer than 60 seconds. The MVP adds no response-body, streaming, or WebSocket
idle timeout. SSE has no support guarantee.

## Launchd and lifecycle contract

Lifecycle work starts only in Milestone 2. Targets are existing,
already-bootstrapped jobs in `gui/$UID`, with `RunAtLoad=false` and
`KeepAlive=false`. Configuration contains their labels, never plist paths.
Target plist authoring is service-specific, so Roused ships no generic target
plist. Roused does not install, edit, inspect, or repair target jobs.

Milestone 2 uses a short loopback TCP connect for readiness and a deduplicated
`/bin/launchctl kickstart gui/$UID/<label>` without `-k`. Milestone 3 accounts
for in-flight work and sends best-effort
`/bin/launchctl kill SIGTERM gui/$UID/<label>` only after idle policy and an
optional external check permit it. The external check is argv executed
directly, never through a shell; Roused contains no aria2-specific logic.

### Start and stop commands

A service with `start_command` and `stop_command` uses the same readiness,
lease, idle, `can_stop_command`, and shutdown decisions as a launchd service.
Only the action differs. Both commands are argv executed directly as the Roused
user, never through a shell, with standard streams discarded and arguments never
logged. Each runs in its own process group, because launchd kills the remaining
members of a job's process group when the gateway exits and the command may
leave the service behind.

- The start command must hand the service off and exit within 30 seconds, or its
  process group is killed. A successful command is not repeated for 30 seconds,
  since it need not be idempotent while the service boots; any other outcome
  uses the ordinary five-second cooldown.
- The upstream port, not the exit status, decides whether a stop worked. The
  stop command and the wait for the port to close share one 10-second limit.
  Only an exit status of zero is worth waiting on; after any other outcome the
  port is checked once.
- From the atomic stop decision until that result, requests receive the loading
  response and cannot reach or start the service.
- If the port is still open, the attempt had no effect: the service becomes
  eligible again after another full idle timeout. This also applies when the
  stop command cannot be executed. A closed port completes the generation.

The rules below about recording one `launchctl` stop attempt per generation
apply to launchd services only.

### Gateway shutdown

The gateway treats `SIGTERM` and `SIGINT` as coordinated termination. It closes
a request-admission gate at the earliest proxy-context boundary, then allows at
most five seconds for pre-lease admission, in-flight service leases, and wake
commands to drain. Each independently quiescent service is handled
concurrently; a busy service does not block cleanup of another service. New or
buffered requests that cross the closed gate receive a deterministic `503`
shutdown response and cannot acquire a lifecycle lease or initiate a wake.
`SIGQUIT` closes the same admission gate and completes the same cleanup before
entering Pingora's graceful-upgrade path; it is not a Roused reload protocol.

For every configured label that becomes quiescent within that window, shutdown
runs one stop decision without applying the ordinary idle timeout or checker
retry cooldown. It still honors `can_stop_command`, does not duplicate a stop
attempt already in progress, and atomically rechecks request generation,
in-flight count, and launch state before spawning `launchctl`. The checker and
the `launchctl kill SIGTERM` call each have a five-second timeout. Roused owns
and awaits those child tasks and all stop tasks already in progress before its
background lifecycle service exits.

During ordinary idle monitoring, a vetoed, failed, or timed-out
`can_stop_command` leaves the unchanged idle generation eligible for another
check after the 30-second retry cooldown. This includes the initial lifecycle
generation for every configured label, even when the gateway has not awakened
that service; a checker must therefore safely handle an already-stopped target
and return success when stopping that state is safe. Once a permitted
`launchctl kill SIGTERM` command starts, its generation remains recorded as
having received one best-effort stop attempt regardless of whether launchctl
succeeds, fails, or times out. Roused does not repeat launchctl for that
generation. Failure to start launchctl itself accepts no stop attempt, so
ordinary monitoring retries the full decision, including the checker, after
the same cooldown. Configured-host activity creates a new generation, and a
gateway restart creates fresh in-memory lifecycle state. Shutdown cleanup
performs its single bounded checker decision without waiting for the ordinary
retry cycle.

The shutdown is best effort: an undrained request or wake, a vetoed, failed, or
timed-out check, invalidating activity, and launchctl failure all leave the
target running. Cleanup considers every configured label; Roused does not
persist provenance proving which gateway instance woke a job. There is no
target PID discovery, process-exit wait, escalation, or target-specific drain
protocol.

The signal watcher requests cleanup and waits for its completion before
returning `SIGTERM`, `SIGINT`, or `SIGQUIT` to Pingora. That coordination wait
has a 25-second fail-safe so an internal cleanup defect cannot block gateway
termination indefinitely. Pingora's subsequent grace period is fixed at one
second and its final runtime shutdown timeout is zero seconds. Thus normal
termination takes the actual cleanup duration plus about one second. A request
or checker timeout ordinarily produces about a six-second exit; the bounded
five-second drain, five-second checker, five-second launchctl call, and
one-second timed-out-child cleanup can make the longest legitimate sequential
launchd service path approach 16 seconds before Pingora teardown. A stop command's
10-second limit raises this to 21 seconds. Configured services
remain concurrent, so their number does not multiply that bound. A request
that outlives the five-second drain deadline may be interrupted during the
following Pingora grace period.

Pingora's `SIGQUIT` path adds its fixed five-second graceful-upgrade delay after
Roused cleanup and before the one-second grace period. Generated gateway plists
set integer `ExitTimeOut=30` as a launchd safety ceiling for these bounded
paths; it does not delay an earlier exit. A crash, `SIGKILL`, or another
unhandled terminating signal cannot perform cleanup. A replacement gateway
creates fresh lifecycle state for all configured labels and therefore adopts a
surviving target with a fresh idle timeout; post-restart activity resets that
new timeout. A deliberate restart is stop-then-start: the old gateway cannot
distinguish it from permanent stop, cleans quiescent targets, and the
replacement does not eagerly wake them.

Both gateway plists set `RunAtLoad=true`, `KeepAlive=true`, and `ExitTimeOut=30`.
`init-gateway-plist` defines a current-user LaunchAgent that the operator lints
and bootstraps manually; `service install` defines and loads the LaunchDaemon.
Neither gateway runs as root or uses sudo or a privileged broker.

## Explicit non-goals

- containers, Apple container support, direct process supervision, and
  commands that do not hand a service off and exit;
- real aria2, removable-volume, TCC, or disk-throttling validation;
- installing, editing, discovering, or repairing target plists;
- native HTTP/JSON-RPC stop-check adapters;
- SSE support or investigation;
- config reload, persistence, aliases, dashboard, admin API, or metrics;
- gateway-owned authentication, certificate issuance or renewal, SNI
  certificate selection, HTTP/2 or HTTP/3, or public-access hardening;
- rate limits, body-size or CORS policy, `Forwarded` synthesis,
  `X-Forwarded-Prefix`, and cookie or redirect rewriting;
- target-specific graceful drain protocols, SIGKILL escalation, PID discovery,
  and repair of a target's restart policy; and
- broad launchd, security, performance, or proxy-conformance audits.

## Research notes

The Pingora spike was verified on Apple-silicon macOS with Rust/Cargo 1.97.1
and CMake 4.4.0. CMake is a build-time requirement caused by Pingora's native
dependency graph; it is not required merely to run the resulting executable.
Relevant upstream references include the
[Pingora repository](https://github.com/cloudflare/pingora) and its open
[macOS SSE report](https://github.com/cloudflare/pingora/issues/841).
