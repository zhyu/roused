use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::control::{ServiceControl, run_command};

pub(crate) struct WakeTarget {
    control: Arc<ServiceControl>,
    state: Mutex<LaunchState>,
    launcher: Arc<dyn Launcher>,
}

#[derive(Clone, Copy, Debug)]
enum LaunchState {
    Eligible,
    Launching,
    CoolingDownUntil(Instant),
}

pub(crate) trait Launcher: Send + Sync {
    fn start(&self, target: Arc<WakeTarget>);
}

struct CommandLauncher;

impl WakeTarget {
    pub(crate) fn new(control: Arc<ServiceControl>) -> Arc<Self> {
        Self::with_launcher(control, Arc::new(CommandLauncher))
    }

    pub(crate) fn with_launcher(
        control: Arc<ServiceControl>,
        launcher: Arc<dyn Launcher>,
    ) -> Arc<Self> {
        Arc::new(Self {
            control,
            state: Mutex::new(LaunchState::Eligible),
            launcher,
        })
    }

    pub(crate) fn request_launch(self: &Arc<Self>) {
        self.request_launch_at(Instant::now());
    }

    pub(crate) fn allow_launch_after_stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        *state = LaunchState::Eligible;
    }

    pub(crate) fn launch_in_progress(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        matches!(*state, LaunchState::Launching)
    }

    fn request_launch_at(self: &Arc<Self>, now: Instant) {
        let should_start = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            match *state {
                LaunchState::Eligible => {
                    *state = LaunchState::Launching;
                    true
                }
                LaunchState::Launching => false,
                LaunchState::CoolingDownUntil(until) if now < until => false,
                LaunchState::CoolingDownUntil(_) => {
                    *state = LaunchState::Launching;
                    true
                }
            }
        };

        if should_start {
            self.launcher.start(Arc::clone(self));
        }
    }

    fn launch_finished_at(&self, now: Instant, cooldown: Duration) {
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        *state = LaunchState::CoolingDownUntil(now + cooldown);
    }
}

impl Launcher for CommandLauncher {
    fn start(&self, target: Arc<WakeTarget>) {
        tokio::spawn(async move {
            let control = &target.control;
            log::info!(
                "{} started for configured service {}",
                control.start_action(),
                control.name()
            );
            let outcome = run_command(&control.start_spec()).await;
            target.launch_finished_at(Instant::now(), control.cooldown_after_start(&outcome));
            outcome.log(module_path!(), control.start_action(), control.name());
        });
    }
}

pub(crate) fn current_user_id() -> u32 {
    // SAFETY: getuid takes no arguments and has no safety preconditions.
    unsafe { libc::getuid() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::RETRY_COOLDOWN;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct CountingLauncher {
        calls: AtomicUsize,
    }

    impl Launcher for CountingLauncher {
        fn start(&self, _target: Arc<WakeTarget>) {
            self.calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn control() -> Arc<ServiceControl> {
        Arc::new(ServiceControl::Launchd {
            label: "net.test.wake".to_owned(),
            user_id: 501,
        })
    }

    #[test]
    fn concurrent_requests_and_cooldown_deduplicate_launches() {
        let launcher = Arc::new(CountingLauncher::default());
        let target = WakeTarget::with_launcher(control(), launcher.clone());
        let barrier = Arc::new(Barrier::new(20));
        std::thread::scope(|scope| {
            for _ in 0..20 {
                let target = Arc::clone(&target);
                let barrier = Arc::clone(&barrier);
                scope.spawn(move || {
                    barrier.wait();
                    target.request_launch();
                });
            }
        });
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);
        assert!(target.launch_in_progress());

        let finished = Instant::now();
        target.launch_finished_at(finished, RETRY_COOLDOWN);
        assert!(!target.launch_in_progress());
        for offset in [
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_secs(4),
        ] {
            target.request_launch_at(finished + offset);
        }
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);

        target.request_launch_at(finished + RETRY_COOLDOWN);
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn intentional_stop_makes_the_next_wake_immediately_eligible() {
        let launcher = Arc::new(CountingLauncher::default());
        let target = WakeTarget::with_launcher(control(), launcher.clone());
        target.request_launch();
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 1);
        target.launch_finished_at(Instant::now(), RETRY_COOLDOWN);

        target.allow_launch_after_stop();
        target.request_launch();
        assert_eq!(launcher.calls.load(Ordering::SeqCst), 2);
    }
}
