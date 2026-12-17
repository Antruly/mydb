//! Single-process Windows service. The installer owns deployment and policy.
#[cfg(windows)]
mod native;
#[cfg(windows)]
pub use native::{dispatch, ready, starting, stopping};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Phase {
    Starting,
    Running,
    Stopping,
    Stopped,
}

#[derive(Debug, Default)]
struct Lifecycle {
    phase: Option<Phase>,
    checkpoint: u32,
}

impl Lifecycle {
    // Only real startup/drain milestones advance checkpoints. Never let a late
    // notification publish a running state or use a closed SCM context again.
    fn advance(&mut self, next: Phase) -> bool {
        use Phase::*;
        match (self.phase, next) {
            (Some(Stopped), _) => return false,
            (_, Stopped) | (Some(Starting), Running) => self.checkpoint = 0,
            (None, Starting) | (Some(Running), Stopping) => self.checkpoint = 1,
            (Some(Starting), Starting) | (Some(Stopping), Stopping) => self.checkpoint += 1,
            _ => return false,
        }
        self.phase = Some(next);
        true
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::{valid_name, Lifecycle, Phase::*};

    #[test]
    fn stop_during_drain_is_terminal_and_cannot_reopen_status() {
        let mut lifecycle = Lifecycle::default();
        for (phase, checkpoint) in [
            (Starting, 1),
            (Starting, 2),
            (Running, 0),
            (Stopping, 1),
            (Stopping, 2),
            (Stopped, 0),
        ] {
            assert!(lifecycle.advance(phase));
            assert_eq!(lifecycle.checkpoint, checkpoint);
            if phase == Stopping {
                assert!(!lifecycle.advance(Running));
            }
        }
        for phase in [Starting, Stopping, Running, Stopped] {
            assert!(!lifecycle.advance(phase));
        }
    }

    #[test]
    fn failed_initialization_never_becomes_running() {
        let mut lifecycle = Lifecycle::default();
        assert!(lifecycle.advance(Starting));
        assert!(lifecycle.advance(Stopped));
        assert!(!lifecycle.advance(Running));
        assert_eq!(lifecycle.phase, Some(Stopped));
    }

    #[test]
    fn instance_names_are_single_path_components() {
        assert!(valid_name("db_2-west"));
        for invalid in ["", "--help", "a/b", "a b", "..", "x\\y", &"z".repeat(65)] {
            assert!(!valid_name(invalid));
        }
    }
}
