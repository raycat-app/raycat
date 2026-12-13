use std::time::Duration;

use crate::{Health, Status};

/// Накопленные сведения о здоровье одного узла.
#[derive(Debug, Clone, Default)]
pub(crate) struct NodeState {
    last_checked: Option<Duration>,
    pub(crate) failures: u32,
    ever_alive: bool,
    pub(crate) latency_ms: Option<u64>,
    pub(crate) alive_since: Option<Duration>,
    pub(crate) last_error: Option<String>,
    /// На этом шаге пришла новая проверка.
    pub(crate) fresh: bool,
    /// Подряд идущих проверок, на которых узел заметно быстрее текущего.
    pub(crate) gain_streak: u32,
}

impl NodeState {
    pub(crate) fn observe(&mut self, health: &Health) {
        if self
            .last_checked
            .is_some_and(|last| health.checked_at == last)
        {
            return;
        }
        // Проверка с меньшим временем — не повтор, а шаг часов назад. Если её пропустить,
        // узел застыл бы до тех пор, пока стенные часы не догонят прежнее значение.
        self.last_checked = Some(health.checked_at);
        self.fresh = true;
        if health.alive {
            self.failures = 0;
            self.ever_alive = true;
            self.latency_ms = Some(health.latency_ms);
            self.last_error = None;
            if self.alive_since.is_none() {
                self.alive_since = Some(health.checked_at);
            }
        } else {
            self.failures = self.failures.saturating_add(1);
            self.alive_since = None;
            self.last_error.clone_from(&health.error);
        }
    }

    pub(crate) fn status(&self, threshold: u32) -> Status {
        if self.failures >= threshold {
            Status::Dead
        } else if self.ever_alive {
            Status::Alive
        } else {
            Status::Unknown
        }
    }

    pub(crate) fn last_check_ok(&self) -> bool {
        self.ever_alive && self.failures == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(at: u64, alive: bool) -> Health {
        Health {
            tag: "node-001-main".to_owned(),
            alive,
            latency_ms: 30,
            checked_at: Duration::from_secs(at),
            error: (!alive).then(|| "тайм-аут".to_owned()),
        }
    }

    #[test]
    fn a_repeated_check_is_ignored() {
        let mut state = NodeState::default();
        state.observe(&check(100, true));
        state.observe(&check(100, false));
        assert!(state.last_check_ok());
        assert!(state.fresh);
    }

    #[test]
    fn a_clock_step_back_is_a_new_check() {
        let mut state = NodeState::default();
        state.observe(&check(1_000, true));
        assert_eq!(state.status(1), Status::Alive);

        state.observe(&check(900, false));
        assert_eq!(state.failures, 1);
        assert_eq!(state.status(1), Status::Dead);
        assert_eq!(state.last_error.as_deref(), Some("тайм-аут"));

        // Повтор той же проверки после шага назад новой не считается.
        state.observe(&check(900, false));
        assert_eq!(state.failures, 1);
    }
}
