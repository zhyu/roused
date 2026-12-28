use crate::control::{
    CommandOutcome, ServiceControl, finish_command, spawn_command, terminate_timed_out_child,
    upstream_is_ready,
};
use crate::wake::WakeTarget;
use async_trait::async_trait;
use pingora::server::ShutdownWatch;
use pingora::services::background::BackgroundService;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::process::Command;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tokio::time::{MissedTickBehavior, interval, sleep, timeout};

const IDLE_SCAN_INTERVAL: Duration = Duration::from_millis(100);
const PORT_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(100);
const SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(20);
pub(crate) const STOP_CHECK_TIMEOUT: Duration = Duration::from_secs(5);
pub(crate) const STOP_CHECK_RETRY: Duration = Duration::from_secs(30);
pub(crate) const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) struct RequestGate {
    state: Mutex<RequestGateState>,
    changed: Notify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ShutdownPhase {
    Running,
    Requested,
    Completed,
}

pub(crate) struct ShutdownCoordinator {
    request_gate: Arc<RequestGate>,
    phase: watch::Sender<ShutdownPhase>,
}

#[derive(Debug)]
struct RequestGateState {
    accepting: bool,
    admitted: usize,
}

pub(crate) struct RequestAdmission {
    gate: Arc<RequestGate>,
    released: bool,
}

pub(crate) struct ServiceLifecycle {
    control: Arc<ServiceControl>,
    idle_timeout: Duration,
    can_stop_command: Option<Vec<String>>,
    wake_target: Arc<WakeTarget>,
    state: Mutex<LifecycleState>,
}

#[derive(Debug)]
struct LifecycleState {
    in_flight: usize,
    last_completed: Instant,
    idle_since: Instant,
    generation: u64,
    attempt_in_progress: bool,
    /// A stop command is running or its port has not closed yet.
    stopping: bool,
    last_check_finished: Option<Instant>,
    stop_attempted_generation: Option<u64>,
}

pub(crate) struct ServiceLease {
    lifecycle: Arc<ServiceLifecycle>,
    released: bool,
}

#[derive(Clone)]
pub(crate) struct IdleMonitor {
    services: Vec<Arc<ServiceLifecycle>>,
    request_gate: Arc<RequestGate>,
    shutdown: Arc<ShutdownCoordinator>,
}

#[derive(Debug)]
struct StopAttempt {
    generation: u64,
    can_stop_command: Option<Vec<String>>,
    requires_idle_timeout: bool,
}

#[derive(Debug, Eq, PartialEq)]
enum ShutdownPreparation {
    CleanupNeeded,
    ExistingAttempt,
    AlreadySignalled,
}

#[derive(Debug)]
enum ShutdownAttempt {
    Ready(StopAttempt),
    Busy,
    AlreadySignalled,
}

#[derive(Debug, Eq, PartialEq)]
enum StopCheckOutcome {
    Allowed,
    Vetoed,
    Failed,
    TimedOut,
}

#[derive(Debug, Eq, PartialEq)]
struct StopCheckSpec {
    program: String,
    arguments: Vec<String>,
    timeout: Duration,
}

enum StopStart<T> {
    Started(T),
    Obsolete,
    Failed,
}

impl RequestGate {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RequestGateState {
                accepting: true,
                admitted: 0,
            }),
            changed: Notify::new(),
        })
    }

    pub(crate) fn admit(self: &Arc<Self>) -> Option<RequestAdmission> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if !state.accepting {
            return None;
        }
        state.admitted = state
            .admitted
            .checked_add(1)
            .expect("request admission count overflowed");
        drop(state);
        Some(RequestAdmission {
            gate: Arc::clone(self),
            released: false,
        })
    }

    pub(crate) fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.accepting = false;
        let drained = state.admitted == 0;
        drop(state);
        if drained {
            self.changed.notify_one();
        }
    }

    async fn wait_for_drain_until(&self, deadline: Instant) -> bool {
        loop {
            let changed = self.changed.notified();
            let drained = {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.admitted == 0
            };
            if drained {
                return true;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            if timeout(remaining, changed).await.is_err() {
                let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                return state.admitted == 0;
            }
        }
    }

    fn release(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.admitted = state
            .admitted
            .checked_sub(1)
            .expect("request admission released without an admitted request");
        let drained = state.admitted == 0;
        drop(state);
        if drained {
            self.changed.notify_one();
        }
    }
}

impl ShutdownCoordinator {
    pub(crate) fn new(request_gate: Arc<RequestGate>) -> Arc<Self> {
        let (phase, _) = watch::channel(ShutdownPhase::Running);
        Arc::new(Self {
            request_gate,
            phase,
        })
    }

    pub(crate) fn request(&self) {
        self.request_gate.close();
        self.phase.send_if_modified(|phase| {
            if *phase == ShutdownPhase::Running {
                *phase = ShutdownPhase::Requested;
                true
            } else {
                false
            }
        });
    }

    async fn wait_for_request(&self) {
        let mut phase = self.phase.subscribe();
        if *phase.borrow_and_update() != ShutdownPhase::Running {
            return;
        }
        let _ = phase
            .wait_for(|phase| *phase != ShutdownPhase::Running)
            .await;
    }

    pub(crate) fn complete(&self) {
        self.phase.send_if_modified(|phase| {
            if *phase != ShutdownPhase::Completed {
                *phase = ShutdownPhase::Completed;
                true
            } else {
                false
            }
        });
    }

    pub(crate) async fn wait_for_completion(&self, max_wait: Duration) -> bool {
        timeout(max_wait, async {
            let mut phase = self.phase.subscribe();
            if *phase.borrow_and_update() == ShutdownPhase::Completed {
                return;
            }
            let _ = phase
                .wait_for(|phase| *phase == ShutdownPhase::Completed)
                .await;
        })
        .await
        .is_ok()
    }
}

impl Drop for RequestAdmission {
    fn drop(&mut self) {
        if !self.released {
            self.gate.release();
            self.released = true;
        }
    }
}

impl ServiceLifecycle {
    pub(crate) fn new(
        control: Arc<ServiceControl>,
        idle_timeout: Duration,
        can_stop_command: Option<Vec<String>>,
        wake_target: Arc<WakeTarget>,
    ) -> Arc<Self> {
        Self::new_at(
            control,
            idle_timeout,
            can_stop_command,
            wake_target,
            Instant::now(),
        )
    }

    fn new_at(
        control: Arc<ServiceControl>,
        idle_timeout: Duration,
        can_stop_command: Option<Vec<String>>,
        wake_target: Arc<WakeTarget>,
        now: Instant,
    ) -> Arc<Self> {
        Arc::new(Self {
            control,
            idle_timeout,
            can_stop_command,
            wake_target,
            state: Mutex::new(LifecycleState {
                in_flight: 0,
                last_completed: now,
                idle_since: now,
                generation: 0,
                attempt_in_progress: false,
                stopping: false,
                last_check_finished: None,
                stop_attempted_generation: None,
            }),
        })
    }

    pub(crate) fn note_request_arrival(&self) {
        self.note_request_arrival_at(Instant::now());
    }

    fn note_request_arrival_at(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.idle_since = now;
        state.generation = state.generation.wrapping_add(1);
        state.last_check_finished = None;
        state.stop_attempted_generation = None;
    }

    pub(crate) fn acquire(self: &Arc<Self>) -> ServiceLease {
        self.acquire_at(Instant::now())
    }

    fn acquire_at(self: &Arc<Self>, _now: Instant) -> ServiceLease {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.in_flight = state
            .in_flight
            .checked_add(1)
            .expect("service in-flight count overflowed");
        state.generation = state.generation.wrapping_add(1);
        state.last_check_finished = None;
        state.stop_attempted_generation = None;
        drop(state);
        ServiceLease {
            lifecycle: Arc::clone(self),
            released: false,
        }
    }

    fn release_at(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.in_flight = state
            .in_flight
            .checked_sub(1)
            .expect("service lease released without an in-flight request");
        state.last_completed = now;
        state.idle_since = now;
        state.generation = state.generation.wrapping_add(1);
        state.last_check_finished = None;
        state.stop_attempted_generation = None;
    }

    fn begin_stop_attempt_at(&self, now: Instant) -> Option<StopAttempt> {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.in_flight != 0
            || state.attempt_in_progress
            || self.wake_target.launch_in_progress()
            || now.saturating_duration_since(state.idle_since) < self.idle_timeout
            || state.stop_attempted_generation == Some(state.generation)
            || state
                .last_check_finished
                .is_some_and(|finished| now.saturating_duration_since(finished) < STOP_CHECK_RETRY)
        {
            return None;
        }

        state.attempt_in_progress = true;
        Some(StopAttempt {
            generation: state.generation,
            can_stop_command: self.can_stop_command.clone(),
            requires_idle_timeout: true,
        })
    }

    fn prepare_shutdown(&self) -> ShutdownPreparation {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.attempt_in_progress {
            ShutdownPreparation::ExistingAttempt
        } else if state.stop_attempted_generation == Some(state.generation) {
            ShutdownPreparation::AlreadySignalled
        } else {
            ShutdownPreparation::CleanupNeeded
        }
    }

    fn begin_shutdown_attempt(&self) -> ShutdownAttempt {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.stop_attempted_generation == Some(state.generation) {
            return ShutdownAttempt::AlreadySignalled;
        }
        if state.in_flight != 0
            || state.attempt_in_progress
            || self.wake_target.launch_in_progress()
        {
            return ShutdownAttempt::Busy;
        }

        state.attempt_in_progress = true;
        ShutdownAttempt::Ready(StopAttempt {
            generation: state.generation,
            can_stop_command: self.can_stop_command.clone(),
            requires_idle_timeout: false,
        })
    }

    fn finish_vetoed_attempt_at(&self, attempt: &StopAttempt, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.attempt_in_progress = false;
        if state.generation == attempt.generation && state.in_flight == 0 {
            state.last_check_finished = Some(now);
        }
    }

    fn start_allowed_attempt_at<T, F>(
        &self,
        attempt: &StopAttempt,
        now: Instant,
        start_stop: F,
    ) -> StopStart<T>
    where
        F: FnOnce() -> Option<T>,
    {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        if state.generation != attempt.generation
            || state.in_flight != 0
            || self.wake_target.launch_in_progress()
            || (attempt.requires_idle_timeout
                && now.saturating_duration_since(state.idle_since) < self.idle_timeout)
        {
            state.attempt_in_progress = false;
            return StopStart::Obsolete;
        }

        if let Some(child) = start_stop() {
            // This separate launch-state lock is always taken after the lifecycle
            // lock, matching the request path's lifecycle-then-wake ordering.
            self.wake_target.allow_launch_after_stop();
            state.stop_attempted_generation = Some(state.generation);
            state.stopping = self.control.stop_confirmation().is_some();
            StopStart::Started(child)
        } else {
            state.attempt_in_progress = false;
            state.last_check_finished = Some(now);
            StopStart::Failed
        }
    }

    fn finish_started_stop_command(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.attempt_in_progress = false;
        state.stopping = false;
    }

    /// Leaves the service eligible for another attempt after a full idle
    /// timeout, because its port shows that the stop had no effect.
    fn finish_ineffective_stop_command_at(&self, now: Instant) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.attempt_in_progress = false;
        state.stopping = false;
        state.stop_attempted_generation = None;
        state.idle_since = now;
    }

    /// Requests must neither reach nor start a service that a stop command is
    /// still taking down.
    pub(crate) fn is_stopping(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        state.stopping
    }

    fn stop_check_spec(command: Vec<String>, check_timeout: Duration) -> StopCheckSpec {
        let mut command = command.into_iter();
        StopCheckSpec {
            program: command
                .next()
                .expect("validated stop-check command is nonempty"),
            arguments: command.collect(),
            timeout: check_timeout,
        }
    }

    async fn confirm_stop(&self, outcome: &CommandOutcome, deadline: Instant) {
        let Some(upstream) = self.control.stop_confirmation() else {
            self.finish_started_stop_command();
            return;
        };
        while upstream_is_ready(upstream).await {
            // Only a successful command may still be stopping the service.
            if *outcome != CommandOutcome::Succeeded || Instant::now() >= deadline {
                self.finish_ineffective_stop_command_at(Instant::now());
                log::warn!(
                    "configured service {} is still listening after its stop command",
                    self.control.name()
                );
                return;
            }
            sleep(PORT_CLOSE_POLL_INTERVAL).await;
        }
        self.finish_started_stop_command();
        log::info!(
            "configured service {} is no longer listening",
            self.control.name()
        );
    }

    async fn run_stop_attempt(self: Arc<Self>, attempt: StopAttempt) {
        let action = self.control.stop_action();
        let name = self.control.name();
        let outcome = match attempt.can_stop_command.clone() {
            Some(command) => {
                run_stop_check(Self::stop_check_spec(command, STOP_CHECK_TIMEOUT)).await
            }
            None => StopCheckOutcome::Allowed,
        };

        match outcome {
            StopCheckOutcome::Allowed => {
                let spec = self.control.stop_spec();
                // The deadline also covers waiting for the port to close.
                let deadline = Instant::now() + spec.timeout;
                match self.start_allowed_attempt_at(&attempt, Instant::now(), || {
                    match spawn_command(&spec) {
                        Some(child) => Some(Some(child)),
                        // An operator command that cannot run is settled by the
                        // port like any other failure.
                        None => self.control.stop_confirmation().map(|_| None),
                    }
                }) {
                    StopStart::Started(child) => {
                        log::info!("{action} started for configured service {name}");
                        let outcome = match child {
                            Some(child) => finish_command(child, &spec).await,
                            None => CommandOutcome::NotExecuted,
                        };
                        outcome.log(module_path!(), action, name);
                        self.confirm_stop(&outcome, deadline).await;
                    }
                    StopStart::Obsolete => {
                        log::info!("obsolete stop decision discarded for configured service {name}")
                    }
                    StopStart::Failed => {
                        log::warn!("{action} failed to start for configured service {name}")
                    }
                }
            }
            StopCheckOutcome::Vetoed => {
                self.finish_vetoed_attempt_at(&attempt, Instant::now());
                log::info!("stop check vetoed shutdown for configured service {}", name);
            }
            StopCheckOutcome::Failed => {
                self.finish_vetoed_attempt_at(&attempt, Instant::now());
                log::warn!("stop check failed for configured service {}", name);
            }
            StopCheckOutcome::TimedOut => {
                self.finish_vetoed_attempt_at(&attempt, Instant::now());
                log::warn!("stop check timed out for configured service {}", name);
            }
        }
    }
}

impl ServiceLease {
    fn release_at(&mut self, now: Instant) {
        if !self.released {
            self.lifecycle.release_at(now);
            self.released = true;
        }
    }
}

impl Drop for ServiceLease {
    fn drop(&mut self) {
        self.release_at(Instant::now());
    }
}

impl IdleMonitor {
    pub(crate) fn new(
        services: Vec<Arc<ServiceLifecycle>>,
        request_gate: Arc<RequestGate>,
        shutdown: Arc<ShutdownCoordinator>,
    ) -> Self {
        Self {
            services,
            request_gate,
            shutdown,
        }
    }

    fn scan_at(&self, now: Instant, attempts: &mut JoinSet<()>) {
        while let Some(result) = attempts.try_join_next() {
            if let Err(error) = result {
                log::warn!("configured-service stop task failed: {error}");
            }
        }
        for service in &self.services {
            if let Some(attempt) = service.begin_stop_attempt_at(now) {
                attempts.spawn(Arc::clone(service).run_stop_attempt(attempt));
            }
        }
    }

    async fn cleanup_at_shutdown(&self, attempts: &mut JoinSet<()>) {
        log::info!("gateway shutdown cleanup started");
        self.request_gate.close();
        let deadline = Instant::now() + SHUTDOWN_DRAIN_TIMEOUT;
        if !self.request_gate.wait_for_drain_until(deadline).await {
            log::warn!(
                "gateway shutdown cleanup left configured services running because request admission did not drain"
            );
        } else {
            for service in &self.services {
                match service.prepare_shutdown() {
                    ShutdownPreparation::CleanupNeeded => {
                        attempts.spawn(cleanup_service_at_shutdown(Arc::clone(service), deadline));
                    }
                    ShutdownPreparation::ExistingAttempt => log::info!(
                        "gateway shutdown cleanup is awaiting an existing stop attempt for configured service {}",
                        service.control.name()
                    ),
                    ShutdownPreparation::AlreadySignalled => log::info!(
                        "gateway shutdown cleanup did not duplicate an accepted stop for configured service {}",
                        service.control.name()
                    ),
                }
            }
        }

        while let Some(result) = attempts.join_next().await {
            if let Err(error) = result {
                log::warn!("configured-service stop task failed: {error}");
            }
        }
        log::info!("gateway shutdown cleanup completed");
    }
}

#[async_trait]
impl BackgroundService for IdleMonitor {
    async fn start(&self, mut shutdown: ShutdownWatch) {
        let mut scan = interval(IDLE_SCAN_INTERVAL);
        scan.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut attempts = JoinSet::new();
        let requested = self.shutdown.wait_for_request();
        tokio::pin!(requested);
        loop {
            tokio::select! {
                _ = &mut requested => {
                    self.cleanup_at_shutdown(&mut attempts).await;
                    self.shutdown.complete();
                    break;
                },
                _ = shutdown.changed() => {
                    self.shutdown.request();
                    self.cleanup_at_shutdown(&mut attempts).await;
                    self.shutdown.complete();
                    break;
                },
                _ = scan.tick() => self.scan_at(Instant::now(), &mut attempts),
            }
        }
    }
}

async fn cleanup_service_at_shutdown(service: Arc<ServiceLifecycle>, deadline: Instant) {
    loop {
        match service.begin_shutdown_attempt() {
            ShutdownAttempt::Ready(attempt) => {
                Arc::clone(&service).run_stop_attempt(attempt).await;
                return;
            }
            ShutdownAttempt::AlreadySignalled => {
                log::info!(
                    "gateway shutdown cleanup did not duplicate an accepted stop for configured service {}",
                    service.control.name()
                );
                return;
            }
            ShutdownAttempt::Busy if Instant::now() >= deadline => {
                log::warn!(
                    "gateway shutdown cleanup left configured service {} running because it did not drain in time",
                    service.control.name()
                );
                return;
            }
            ShutdownAttempt::Busy => sleep(SHUTDOWN_POLL_INTERVAL).await,
        }
    }
}

async fn run_stop_check(spec: StopCheckSpec) -> StopCheckOutcome {
    let mut command = Command::new(spec.program);
    command
        .args(spec.arguments)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let Ok(mut child) = command.spawn() else {
        return StopCheckOutcome::Failed;
    };
    match timeout(spec.timeout, child.wait()).await {
        Ok(Ok(status)) if status.success() => StopCheckOutcome::Allowed,
        Ok(Ok(_)) => StopCheckOutcome::Vetoed,
        Ok(Err(_)) => StopCheckOutcome::Failed,
        Err(_) => {
            terminate_timed_out_child(&mut child).await;
            StopCheckOutcome::TimedOut
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wake::Launcher;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct PendingLauncher;

    impl Launcher for PendingLauncher {
        fn start(&self, _target: Arc<WakeTarget>) {}
    }

    fn control(label: &str) -> Arc<ServiceControl> {
        Arc::new(ServiceControl::Launchd {
            label: label.to_owned(),
            user_id: 501,
        })
    }

    fn lifecycle_at(
        now: Instant,
        idle_timeout: Duration,
        command: Option<Vec<String>>,
    ) -> Arc<ServiceLifecycle> {
        let wake_target = WakeTarget::new(control("net.test.lifecycle"));
        ServiceLifecycle::new_at(
            control("net.test.lifecycle"),
            idle_timeout,
            command,
            wake_target,
            now,
        )
    }

    #[test]
    fn startup_grace_and_release_accounting_use_explicit_times() {
        let start = Instant::now();
        let lifecycle = lifecycle_at(start, Duration::from_secs(10), None);
        assert!(
            lifecycle
                .begin_stop_attempt_at(start + Duration::from_secs(9))
                .is_none()
        );

        lifecycle.note_request_arrival_at(start + Duration::from_secs(5));
        let mut lease = lifecycle.acquire_at(start + Duration::from_secs(5));
        {
            let state = lifecycle
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            assert_eq!(state.in_flight, 1);
            assert_eq!(state.generation, 2);
        }
        assert!(
            lifecycle
                .begin_stop_attempt_at(start + Duration::from_secs(30))
                .is_none()
        );

        let completed = start + Duration::from_secs(31);
        lease.release_at(completed);
        lease.release_at(completed + Duration::from_secs(1));
        let state = lifecycle
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        assert_eq!(state.in_flight, 0);
        assert_eq!(state.last_completed, completed);
        assert_eq!(state.idle_since, completed);
        assert_eq!(state.generation, 3);
    }

    #[test]
    fn veto_retry_boundary_is_thirty_seconds_while_idle() {
        let start = Instant::now();
        let lifecycle = lifecycle_at(start, Duration::from_secs(1), None);
        let first = lifecycle
            .begin_stop_attempt_at(start + Duration::from_secs(1))
            .unwrap();
        let finished = start + Duration::from_secs(2);
        lifecycle.finish_vetoed_attempt_at(&first, finished);

        assert!(
            lifecycle
                .begin_stop_attempt_at(finished + STOP_CHECK_RETRY - Duration::from_nanos(1))
                .is_none()
        );
        assert!(
            lifecycle
                .begin_stop_attempt_at(finished + STOP_CHECK_RETRY)
                .is_some()
        );
    }

    #[test]
    fn activity_during_check_invalidates_atomic_stop() {
        let start = Instant::now();
        let lifecycle = lifecycle_at(start, Duration::from_secs(1), None);
        let attempt = lifecycle
            .begin_stop_attempt_at(start + Duration::from_secs(1))
            .unwrap();
        lifecycle.note_request_arrival_at(start + Duration::from_secs(2));
        let stop_called = AtomicBool::new(false);
        let outcome =
            lifecycle.start_allowed_attempt_at(&attempt, start + Duration::from_secs(3), || {
                stop_called.store(true, Ordering::SeqCst);
                Some(())
            });
        assert!(matches!(outcome, StopStart::Obsolete));
        assert!(!stop_called.load(Ordering::SeqCst));
    }

    #[test]
    fn no_checker_allows_one_idle_stop() {
        let start = Instant::now();
        let lifecycle = lifecycle_at(start, Duration::from_secs(1), None);
        let attempt = lifecycle
            .begin_stop_attempt_at(start + Duration::from_secs(1))
            .unwrap();
        assert!(attempt.can_stop_command.is_none());
        let outcome =
            lifecycle
                .start_allowed_attempt_at(&attempt, start + Duration::from_secs(1), || Some(()));
        assert!(matches!(outcome, StopStart::Started(())));
        lifecycle.finish_started_stop_command();
        assert!(
            lifecycle
                .begin_stop_attempt_at(start + Duration::from_secs(2))
                .is_none()
        );
    }

    #[test]
    fn checker_spec_preserves_direct_argv_and_fixed_timeout() {
        let spec = ServiceLifecycle::stop_check_spec(
            vec![
                "/absolute/checker".to_owned(),
                "literal argument".to_owned(),
                "$(not-a-shell)".to_owned(),
            ],
            STOP_CHECK_TIMEOUT,
        );
        assert_eq!(
            spec,
            StopCheckSpec {
                program: "/absolute/checker".to_owned(),
                arguments: vec!["literal argument".to_owned(), "$(not-a-shell)".to_owned()],
                timeout: Duration::from_secs(5),
            }
        );
    }

    #[tokio::test]
    async fn closing_request_gate_rejects_new_admission_and_waits_for_existing_guard() {
        let gate = RequestGate::new();
        let admission = gate.admit().expect("initial admission");
        gate.close();
        assert!(gate.admit().is_none());
        assert!(
            !gate
                .wait_for_drain_until(Instant::now() + Duration::from_millis(10))
                .await
        );
        drop(admission);
        assert!(
            gate.wait_for_drain_until(Instant::now() + Duration::from_millis(10))
                .await
        );
    }

    #[tokio::test]
    async fn shutdown_request_is_sticky_and_closes_admission_before_observation() {
        let gate = RequestGate::new();
        let coordinator = ShutdownCoordinator::new(Arc::clone(&gate));

        coordinator.request();

        assert!(gate.admit().is_none());
        timeout(Duration::from_millis(50), coordinator.wait_for_request())
            .await
            .expect("preexisting shutdown request was not observed");
    }

    #[tokio::test]
    async fn shutdown_completion_is_sticky_idempotent_and_never_regresses() {
        let gate = RequestGate::new();
        let coordinator = ShutdownCoordinator::new(gate);

        coordinator.request();
        coordinator.complete();
        coordinator.complete();
        coordinator.request();

        assert_eq!(*coordinator.phase.borrow(), ShutdownPhase::Completed);
        assert!(
            coordinator
                .wait_for_completion(Duration::from_millis(50))
                .await
        );
    }

    #[test]
    fn shutdown_ignores_idle_timeout_but_waits_for_an_active_lease() {
        let start = Instant::now();
        let lifecycle = lifecycle_at(start, Duration::from_secs(3_600), None);
        let lease = lifecycle.acquire_at(start);
        assert_eq!(
            lifecycle.prepare_shutdown(),
            ShutdownPreparation::CleanupNeeded
        );
        assert!(matches!(
            lifecycle.begin_shutdown_attempt(),
            ShutdownAttempt::Busy
        ));
        drop(lease);
        let ShutdownAttempt::Ready(attempt) = lifecycle.begin_shutdown_attempt() else {
            panic!("shutdown did not become eligible after lease release");
        };
        assert!(!attempt.requires_idle_timeout);
    }

    #[test]
    fn idle_and_shutdown_stop_attempts_wait_for_an_in_progress_wake() {
        let start = Instant::now();
        let wake_target = WakeTarget::with_launcher(
            control("net.test.lifecycle.waking"),
            Arc::new(PendingLauncher),
        );
        let lifecycle = ServiceLifecycle::new_at(
            control("net.test.lifecycle.waking"),
            Duration::from_secs(1),
            None,
            Arc::clone(&wake_target),
            start,
        );

        wake_target.request_launch();
        assert!(wake_target.launch_in_progress());
        assert!(
            lifecycle
                .begin_stop_attempt_at(start + Duration::from_secs(60))
                .is_none()
        );
        assert!(matches!(
            lifecycle.begin_shutdown_attempt(),
            ShutdownAttempt::Busy
        ));
    }

    #[test]
    fn started_launchctl_command_closes_generation_until_new_activity() {
        let start = Instant::now();
        let lifecycle = lifecycle_at(start, Duration::from_secs(1), None);
        let attempt = lifecycle
            .begin_stop_attempt_at(start + Duration::from_secs(1))
            .unwrap();
        assert!(matches!(
            lifecycle
                .start_allowed_attempt_at(&attempt, start + Duration::from_secs(1), || Some(())),
            StopStart::Started(())
        ));
        lifecycle.finish_started_stop_command();
        assert!(
            lifecycle
                .begin_stop_attempt_at(start + Duration::from_secs(3_600))
                .is_none()
        );

        let activity = start + Duration::from_secs(3_601);
        lifecycle.note_request_arrival_at(activity);
        assert!(
            lifecycle
                .begin_stop_attempt_at(activity + Duration::from_secs(1))
                .is_some()
        );
    }

    #[tokio::test]
    async fn checker_outcomes_are_conservative_and_bounded() {
        let allowed = run_stop_check(StopCheckSpec {
            program: "/usr/bin/true".to_owned(),
            arguments: Vec::new(),
            timeout: Duration::from_secs(1),
        })
        .await;
        assert_eq!(allowed, StopCheckOutcome::Allowed);

        let vetoed = run_stop_check(StopCheckSpec {
            program: "/usr/bin/false".to_owned(),
            arguments: Vec::new(),
            timeout: Duration::from_secs(1),
        })
        .await;
        assert_eq!(vetoed, StopCheckOutcome::Vetoed);

        let missing = run_stop_check(StopCheckSpec {
            program: "/path/that/does/not/exist".to_owned(),
            arguments: Vec::new(),
            timeout: Duration::from_secs(1),
        })
        .await;
        assert_eq!(missing, StopCheckOutcome::Failed);

        let timed_out = run_stop_check(StopCheckSpec {
            program: "/bin/sleep".to_owned(),
            arguments: vec!["1".to_owned()],
            timeout: Duration::from_millis(20),
        })
        .await;
        assert_eq!(timed_out, StopCheckOutcome::TimedOut);
    }

    fn command_lifecycle_at(
        now: Instant,
        upstream: std::net::SocketAddr,
        stop: &[&str],
    ) -> Arc<ServiceLifecycle> {
        let control = Arc::new(ServiceControl::Commands {
            host: "command.apps.test".to_owned(),
            upstream,
            start: vec!["/usr/bin/true".to_owned()],
            stop: stop.iter().map(|&value| value.to_owned()).collect(),
        });
        let wake_target = WakeTarget::new(Arc::clone(&control));
        ServiceLifecycle::new_at(control, Duration::from_secs(60), None, wake_target, now)
    }

    #[tokio::test]
    async fn ineffective_stop_command_is_retried_after_a_full_idle_timeout() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let start = Instant::now();
        for stop in ["/usr/bin/false", "/path/that/does/not/exist"] {
            let lifecycle = command_lifecycle_at(start, listener.local_addr().unwrap(), &[stop]);
            let ShutdownAttempt::Ready(attempt) = lifecycle.begin_shutdown_attempt() else {
                panic!("idle command service was not eligible for a stop");
            };
            Arc::clone(&lifecycle).run_stop_attempt(attempt).await;

            assert!(!lifecycle.is_stopping());
            assert!(
                lifecycle
                    .begin_stop_attempt_at(Instant::now() + Duration::from_secs(59))
                    .is_none()
            );
            assert!(
                lifecycle
                    .begin_stop_attempt_at(Instant::now() + Duration::from_secs(61))
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn stop_command_holds_the_stopping_state_until_the_port_closes() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let lifecycle = command_lifecycle_at(
            Instant::now(),
            listener.local_addr().unwrap(),
            &["/usr/bin/true"],
        );
        let ShutdownAttempt::Ready(attempt) = lifecycle.begin_shutdown_attempt() else {
            panic!("idle command service was not eligible for a stop");
        };
        let stop = tokio::spawn(Arc::clone(&lifecycle).run_stop_attempt(attempt));
        sleep(Duration::from_millis(500)).await;
        assert!(lifecycle.is_stopping());
        assert!(!stop.is_finished());

        drop(listener);
        timeout(Duration::from_secs(2), stop)
            .await
            .expect("stop did not finish after the port closed")
            .unwrap();
        assert!(!lifecycle.is_stopping());
        assert!(
            lifecycle
                .begin_stop_attempt_at(Instant::now() + Duration::from_secs(3_600))
                .is_none(),
            "a confirmed stop was repeated without new activity"
        );
    }
}
