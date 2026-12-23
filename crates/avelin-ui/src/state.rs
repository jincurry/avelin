//! Presentation rules for one operation. No GPUI or executor is initialized here.
//!
//! Commands express intent. Only coordinator snapshots confirm execution results.
//! Demonstration transitions are explicit and cannot advance a connected operation.

use crate::{UiPhase, UiResponse, UiSnapshot};
use avelin_core::Operation;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) enum LaunchStatus {
    #[default]
    Idle,
    Pending,
    Succeeded,
    Failed(String),
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UpdateRequest {
    Check,
    Download,
}

pub(crate) struct UiState {
    snapshot: UiSnapshot,
    connected: bool,
    start_requested: bool,
    cancel_requested: bool,
    disconnected: bool,
    operation: Operation,
    responses_open: bool,
    launch_status: LaunchStatus,
    preflight_blocked: Option<String>,
    update_pending: Option<UpdateRequest>,
    update_version: Option<String>,
    update_detail: Option<String>,
    update_launched: bool,
    update_handoff_unknown: bool,
}

impl UiState {
    #[cfg(test)]
    pub(crate) fn new(connected: bool) -> Self {
        Self::for_operation(connected, Operation::Install)
    }

    pub(crate) fn for_operation(connected: bool, operation: Operation) -> Self {
        Self {
            snapshot: UiSnapshot::default(),
            connected,
            start_requested: false,
            cancel_requested: false,
            disconnected: false,
            operation,
            responses_open: connected,
            launch_status: LaunchStatus::Idle,
            preflight_blocked: None,
            update_pending: None,
            update_version: None,
            update_detail: None,
            update_launched: false,
            update_handoff_unknown: false,
        }
    }

    pub(crate) fn snapshot(&self) -> &UiSnapshot {
        &self.snapshot
    }

    pub(crate) fn phase(&self) -> UiPhase {
        // A confirmed terminal result or a reported commit phase takes priority
        // over local intent. Cancelling cannot promise to interrupt committing.
        if self.snapshot.phase.is_terminal() || self.snapshot.phase == UiPhase::Finalizing {
            self.snapshot.phase
        } else if self.cancel_requested {
            UiPhase::Cancelling
        } else if self.awaiting_start() {
            UiPhase::Preparing
        } else {
            self.snapshot.phase
        }
    }

    pub(crate) fn awaiting_start(&self) -> bool {
        self.start_requested && self.snapshot.phase == UiPhase::Ready && !self.cancel_requested
    }

    pub(crate) fn can_start(&self, accepted: bool) -> bool {
        accepted && self.ready_for_action()
    }

    pub(crate) fn ready_for_action(&self) -> bool {
        !self.disconnected
            && !self.start_requested
            && self.phase() == UiPhase::Ready
            && self.update_pending.is_none()
            && !self.update_launched
            && !self.update_handoff_unknown
    }

    pub(crate) fn can_check_update(&self) -> bool {
        self.connected
            && self.responses_open
            && self.ready_for_action()
            && matches!(self.operation, Operation::Repair | Operation::Modify)
    }

    pub(crate) fn can_download_update(&self) -> bool {
        self.can_check_update() && self.update_version.is_some()
    }

    pub(crate) fn request_update(&mut self, download: bool) -> bool {
        if !(if download {
            self.can_download_update()
        } else {
            self.can_check_update()
        }) {
            return false;
        }
        self.update_pending = Some(if download {
            UpdateRequest::Download
        } else {
            UpdateRequest::Check
        });
        self.update_detail = None;
        self.clear_preflight_blocked();
        true
    }

    pub(crate) fn update_pending(&self) -> Option<UpdateRequest> {
        self.update_pending
    }
    pub(crate) fn update_version(&self) -> Option<&str> {
        self.update_version.as_deref()
    }
    pub(crate) fn update_detail(&self) -> Option<&str> {
        self.update_detail.as_deref()
    }
    pub(crate) fn update_launched(&self) -> bool {
        self.update_launched
    }

    fn receive_update(
        &mut self,
        available_version: Option<String>,
        detail: String,
        launched: bool,
    ) -> bool {
        if !self.connected
            || !self.responses_open
            || self.disconnected
            || self.start_requested
            || self.snapshot.phase != UiPhase::Ready
            || self.update_pending.is_none()
            || (launched && self.update_pending != Some(UpdateRequest::Download))
        {
            return false;
        }
        self.update_pending = None;
        self.update_version = available_version;
        self.update_detail = Some(detail);
        self.update_launched = launched;
        true
    }

    /// A maintenance tab change remains local until Start freezes the intent.
    pub(crate) fn set_operation(&mut self, operation: Operation) -> bool {
        if !self.ready_for_action() {
            return false;
        }
        self.operation = operation;
        self.clear_preflight_blocked();
        true
    }

    /// Returns true once, when the view should dispatch a start command.
    pub(crate) fn request_start(&mut self, accepted: bool) -> bool {
        if !self.can_start(accepted) {
            return false;
        }
        self.start_requested = true;
        self.clear_preflight_blocked();
        if !self.connected {
            self.snapshot = UiSnapshot {
                phase: UiPhase::Preparing,
                total: Some(100),
                ..UiSnapshot::default()
            };
        }
        true
    }

    pub(crate) fn can_cancel(&self) -> bool {
        self.operation == Operation::Install
            && !self.disconnected
            && matches!(self.phase(), UiPhase::Preparing | UiPhase::Installing)
    }

    pub(crate) fn can_launch(&self) -> bool {
        self.connected
            && self.responses_open
            && matches!(
                self.operation,
                Operation::Install | Operation::Upgrade | Operation::Repair
            )
            && self.phase() == UiPhase::Succeeded
            && matches!(
                self.launch_status,
                LaunchStatus::Idle | LaunchStatus::Failed(_)
            )
    }

    pub(crate) fn launch_status(&self) -> &LaunchStatus {
        &self.launch_status
    }

    pub(crate) fn request_launch(&mut self) -> bool {
        if !self.can_launch() {
            return false;
        }
        self.launch_status = LaunchStatus::Pending;
        true
    }

    pub(crate) fn receive_response(&mut self, response: UiResponse) -> bool {
        match response {
            UiResponse::UpdateStatus {
                available_version,
                detail,
                launched,
            } => self.receive_update(available_version, detail, launched),
            UiResponse::PreflightBlocked { detail } => self.reject_start(detail),
            UiResponse::LaunchResult { succeeded, detail } => {
                if self.launch_status != LaunchStatus::Pending {
                    return false;
                }
                self.launch_status = if succeeded {
                    LaunchStatus::Succeeded
                } else {
                    LaunchStatus::Failed(detail)
                };
                true
            }
        }
    }

    /// Only a pending local Start may be rejected. A host snapshot, including
    /// Preparing, means execution has begun and must never become retryable here.
    fn reject_start(&mut self, detail: String) -> bool {
        if !self.connected || !self.responses_open || self.disconnected || !self.awaiting_start() {
            return false;
        }
        self.start_requested = false;
        self.preflight_blocked = Some(detail);
        true
    }

    pub(crate) fn preflight_blocked(&self) -> Option<&str> {
        self.preflight_blocked.as_deref()
    }

    pub(crate) fn clear_preflight_blocked(&mut self) {
        self.preflight_blocked = None;
    }

    pub(crate) fn responses_open(&self) -> bool {
        self.responses_open
    }

    pub(crate) fn close_responses(&mut self) -> bool {
        if !self.responses_open {
            return false;
        }
        self.responses_open = false;
        let pending_update = self.update_pending.take();
        if pending_update.is_some() {
            self.update_detail = Some("更新连接已关闭，请关闭此窗口后重新打开维护入口。 / Update connection closed. Close this window and reopen maintenance.".into());
        }
        if pending_update == Some(UpdateRequest::Download) {
            // The child may already have started. Do not allow a concurrent
            // maintenance operation when handoff acknowledgement was lost.
            self.update_handoff_unknown = true;
        }
        if self.launch_status != LaunchStatus::Succeeded {
            self.launch_status = LaunchStatus::Unavailable;
        }
        true
    }

    /// Sending a cancellation request never establishes a cancelled result.
    pub(crate) fn request_cancel(&mut self) -> bool {
        if !self.can_cancel() {
            return false;
        }
        self.cancel_requested = true;
        if !self.connected {
            self.snapshot.phase = UiPhase::Cancelling;
        }
        true
    }

    pub(crate) fn may_close(&self) -> bool {
        !self.phase().is_running()
    }

    pub(crate) fn disconnected(&self) -> bool {
        self.disconnected
    }

    pub(crate) fn receive(&mut self, snapshot: UiSnapshot) -> bool {
        // The first terminal result is immutable for this single-operation view.
        // In particular, Unknown cannot become success or enable an automatic retry.
        if !self.connected || self.disconnected || self.snapshot.phase.is_terminal() {
            return false;
        }
        if self.snapshot == snapshot && self.preflight_blocked.is_none() {
            return false;
        }
        self.snapshot = snapshot;
        self.clear_preflight_blocked();
        true
    }

    /// Covers a dropped snapshot channel and an undeliverable command alike.
    /// A lost connection is neither a successful install nor confirmed cleanup.
    pub(crate) fn disconnect(&mut self, detail: &str) -> bool {
        if !self.connected || self.disconnected {
            return false;
        }
        self.disconnected = true;
        self.clear_preflight_blocked();
        if self.snapshot.phase.is_terminal() {
            return false;
        }
        self.snapshot.phase = UiPhase::Unknown;
        self.snapshot.detail = detail.into();
        true
    }

    pub(crate) fn advance_demo(&mut self) -> bool {
        if self.connected {
            return false;
        }
        match self.snapshot.phase {
            UiPhase::Preparing => self.snapshot.phase = UiPhase::Installing,
            UiPhase::Installing => {
                self.snapshot.completed = (self.snapshot.completed + 7).min(100);
                if self.snapshot.completed == 100 {
                    self.snapshot.phase = UiPhase::Finalizing;
                }
            }
            UiPhase::Cancelling => self.snapshot.phase = UiPhase::Cancelled,
            UiPhase::Finalizing => self.snapshot.phase = UiPhase::Succeeded,
            _ => return false,
        }
        true
    }

    pub(crate) fn reset_demo(&mut self) -> bool {
        if self.connected || !self.phase().is_terminal() {
            return false;
        }
        *self = Self::for_operation(false, self.operation);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_are_ready_only_and_do_not_change_task_snapshots() {
        let mut state = UiState::for_operation(true, Operation::Repair);
        let original = state.snapshot().clone();
        assert!(!state.request_update(true));
        assert!(state.request_update(false));
        assert!(!state.request_update(false));
        assert!(!state.request_start(true));
        assert!(!state.set_operation(Operation::Modify));
        assert!(state.may_close());
        assert!(state.receive_response(UiResponse::UpdateStatus {
            available_version: Some("2.0.0".into()),
            detail: "Available".into(),
            launched: false
        }));
        assert!(state.can_start(true));
        assert!(state.request_update(true));
        assert!(!state.request_start(true));
        assert!(state.receive_response(UiResponse::UpdateStatus {
            available_version: Some("2.0.0".into()),
            detail: "Started".into(),
            launched: true
        }));
        assert!(!state.can_start(true));
        assert!(!state.request_update(false));
        assert!(state.may_close());
        assert_eq!(state.snapshot(), &original);
    }

    #[test]
    fn update_error_can_retry_but_late_feedback_cannot_revive_a_task() {
        let mut state = UiState::for_operation(true, Operation::Modify);
        let failed = UiResponse::UpdateStatus {
            available_version: None,
            detail: "Network failed".into(),
            launched: false,
        };
        assert!(!state.receive_response(failed.clone()));
        assert!(state.request_update(false));
        assert!(state.receive_response(failed.clone()));
        assert!(state.request_update(false));
        assert!(state.receive_response(failed.clone()));
        assert!(state.request_start(true));
        assert!(!state.receive_response(failed.clone()));
        state.receive(snapshot(UiPhase::Failed));
        assert!(!state.request_update(false));
        assert!(!state.receive_response(failed));
        assert_eq!(state.phase(), UiPhase::Failed);
    }

    #[test]
    fn update_handoff_loss_disables_conflicting_maintenance_but_allows_close() {
        let mut state = UiState::for_operation(true, Operation::Repair);
        assert!(state.request_update(false));
        state.receive_response(UiResponse::UpdateStatus {
            available_version: Some("2.0.0".into()),
            detail: String::new(),
            launched: false,
        });
        assert!(state.request_update(true));
        assert!(state.close_responses());
        assert!(!state.can_start(true));
        assert!(state.may_close());
        assert_eq!(state.phase(), UiPhase::Ready);
    }

    #[test]
    fn non_maintenance_and_demo_views_cannot_request_updates() {
        for operation in [
            Operation::Install,
            Operation::Upgrade,
            Operation::Uninstall,
            Operation::Recover,
        ] {
            assert!(!UiState::for_operation(true, operation).request_update(false));
        }
        assert!(!UiState::for_operation(false, Operation::Repair).request_update(false));
    }

    #[test]
    fn uninstall_never_accepts_cancel_or_launch_even_after_success() {
        let mut state = UiState::for_operation(true, Operation::Uninstall);
        assert!(state.may_close());
        assert!(state.request_start(true));
        for phase in [UiPhase::Preparing, UiPhase::Installing, UiPhase::Finalizing] {
            state.receive(snapshot(phase));
            assert!(!state.request_cancel());
            assert!(!state.request_launch());
            assert!(!state.may_close());
        }
        state.receive(snapshot(UiPhase::Succeeded));
        assert!(state.may_close());
        assert!(!state.request_launch());
    }

    #[test]
    fn upgrade_waits_for_a_confirmed_terminal_without_cancel_and_launches_only_after_success() {
        for terminal in [UiPhase::Succeeded, UiPhase::Failed, UiPhase::Unknown] {
            let mut state = UiState::for_operation(true, Operation::Upgrade);
            assert!(state.may_close());
            assert!(state.request_start(true));
            for phase in [UiPhase::Preparing, UiPhase::Installing, UiPhase::Finalizing] {
                state.receive(snapshot(phase));
                assert!(!state.request_cancel());
                assert!(!state.request_launch());
                assert!(!state.may_close());
            }
            state.receive(snapshot(terminal));
            let confirmed = state.snapshot().clone();
            assert!(state.may_close());
            assert_eq!(state.request_launch(), terminal == UiPhase::Succeeded);
            assert!(!state.receive(snapshot(UiPhase::Installing)));
            assert_eq!(state.snapshot(), &confirmed);
        }
    }

    #[test]
    fn launch_response_requires_a_pending_action_and_preserves_terminal_snapshot() {
        let mut state = UiState::new(true);
        assert!(!state.request_launch());
        assert!(!state.receive_response(UiResponse::LaunchResult {
            succeeded: true,
            detail: String::new()
        }));
        state.receive(snapshot(UiPhase::Succeeded));
        let confirmed = state.snapshot().clone();
        assert!(state.request_launch());
        assert!(!state.request_launch());
        assert!(state.receive_response(UiResponse::LaunchResult {
            succeeded: false,
            detail: "access denied".into()
        }));
        assert_eq!(state.snapshot(), &confirmed);
        assert!(state.request_launch());
        assert!(state.receive_response(UiResponse::LaunchResult {
            succeeded: true,
            detail: "pid=1".into()
        }));
        assert_eq!(state.snapshot(), &confirmed);
        assert!(!state.request_launch());
        assert!(!state.receive_response(UiResponse::LaunchResult {
            succeeded: false,
            detail: "late reply".into()
        }));
        state.close_responses();
        assert_eq!(state.launch_status(), &LaunchStatus::Succeeded);
    }

    fn snapshot(phase: UiPhase) -> UiSnapshot {
        UiSnapshot {
            phase,
            completed: 21,
            total: Some(100),
            detail: format!("reported {phase:?}"),
        }
    }

    #[test]
    fn unchanged_snapshots_skip_redraw_unless_they_clear_a_preflight_warning() {
        let mut state = UiState::new(true);
        assert!(state.request_start(true));
        assert!(state.receive_response(UiResponse::PreflightBlocked {
            detail: "Busy".into(),
        }));
        assert!(state.receive(UiSnapshot::default()));
        assert!(state.preflight_blocked().is_none());
        assert!(!state.receive(UiSnapshot::default()));
        assert!(state.receive(snapshot(UiPhase::Installing)));
        assert!(!state.receive(snapshot(UiPhase::Installing)));
        assert!(state.receive(UiSnapshot {
            detail: "New detail".into(),
            ..snapshot(UiPhase::Installing)
        }));
    }

    #[test]
    fn preflight_rejection_enables_one_fresh_start_without_a_task_result() {
        let mut state = UiState::new(true);
        let blocked = || UiResponse::PreflightBlocked {
            detail: "Example (PID 42)".into(),
        };
        assert!(!state.receive_response(blocked()));
        assert!(state.request_start(true));
        assert!(state.receive_response(blocked()));
        assert_eq!(state.phase(), UiPhase::Ready);
        assert!(state.may_close());
        assert_eq!(state.preflight_blocked(), Some("Example (PID 42)"));
        assert!(!state.receive_response(blocked()));
        assert!(!state.request_start(false));
        assert!(state.request_start(true));
        assert!(state.preflight_blocked().is_none());
        assert!(!state.request_start(true));
        assert!(state.receive_response(blocked()));
        state.clear_preflight_blocked();
        assert!(state.preflight_blocked().is_none());
    }

    #[test]
    fn preflight_feedback_cannot_replay_running_terminal_cancelled_or_disconnected_tasks() {
        for phase in [
            UiPhase::Preparing,
            UiPhase::Installing,
            UiPhase::Finalizing,
            UiPhase::Cancelling,
            UiPhase::Succeeded,
            UiPhase::Failed,
            UiPhase::Cancelled,
            UiPhase::Unknown,
        ] {
            let mut state = UiState::new(true);
            assert!(state.request_start(true));
            state.receive(snapshot(phase));
            let confirmed = state.snapshot().clone();
            assert!(!state.receive_response(UiResponse::PreflightBlocked {
                detail: "stale".into()
            }));
            assert_eq!(state.snapshot(), &confirmed);
            assert!(!state.request_start(true));
            assert!(state.preflight_blocked().is_none());
        }
        for disconnect in [false, true] {
            let mut state = UiState::new(true);
            state.request_start(true);
            if disconnect {
                state.disconnect("lost host");
            } else {
                state.request_cancel();
            }
            assert!(!state.receive_response(UiResponse::PreflightBlocked {
                detail: "stale".into()
            }));
            assert!(!state.request_start(true));
        }
    }

    #[test]
    fn start_requires_consent_and_is_dispatched_only_once_while_waiting() {
        let mut state = UiState::new(true);
        assert!(state.may_close());
        assert!(!state.request_start(false));
        assert_eq!(state.phase(), UiPhase::Ready);
        assert!(state.request_start(true));
        assert!(!state.request_start(true));
        assert!(state.awaiting_start());
        assert_eq!(state.phase(), UiPhase::Preparing);
        assert_eq!(state.snapshot().phase, UiPhase::Ready);
        assert!(!state.may_close());
        state.receive(snapshot(UiPhase::Installing));
        assert!(!state.awaiting_start());
        assert!(!state.request_start(true));
        assert!(!state.may_close());
    }

    #[test]
    fn cancel_waits_through_in_flight_progress_until_a_reported_terminal() {
        let mut state = UiState::new(true);
        assert!(!state.request_cancel());
        state.request_start(true);
        assert!(state.request_cancel());
        assert!(!state.request_cancel());
        assert_eq!(state.snapshot().phase, UiPhase::Ready);
        for phase in [UiPhase::Ready, UiPhase::Preparing, UiPhase::Installing] {
            state.receive(snapshot(phase));
            assert_eq!(state.phase(), UiPhase::Cancelling);
            assert!(!state.may_close());
            assert!(!state.can_cancel());
        }
        state.receive(snapshot(UiPhase::Cancelled));
        assert_eq!(state.phase(), UiPhase::Cancelled);
        assert!(state.may_close());
    }

    #[test]
    fn reported_commit_overrides_a_pending_cancel_without_inventing_its_result() {
        for terminal in [UiPhase::Succeeded, UiPhase::Failed, UiPhase::Unknown] {
            let mut state = UiState::new(true);
            state.request_start(true);
            state.request_cancel();
            state.receive(snapshot(UiPhase::Finalizing));
            assert_eq!(state.phase(), UiPhase::Finalizing);
            assert!(!state.can_cancel());
            assert!(!state.request_cancel());
            assert!(!state.may_close());
            state.receive(snapshot(terminal));
            assert_eq!(state.phase(), terminal);
        }
    }

    #[test]
    fn every_first_terminal_is_immutable_even_after_conflicting_results_and_disconnect() {
        for terminal in [
            UiPhase::Succeeded,
            UiPhase::Failed,
            UiPhase::Cancelled,
            UiPhase::Unknown,
        ] {
            let mut state = UiState::new(true);
            let report = snapshot(terminal);
            let detail = report.detail.clone();
            state.receive(report);
            for later in [
                UiPhase::Installing,
                UiPhase::Ready,
                UiPhase::Succeeded,
                UiPhase::Unknown,
            ] {
                assert!(!state.receive(snapshot(later)));
                assert_eq!(state.phase(), terminal);
                assert_eq!(state.snapshot().detail, detail);
            }
            assert!(!state.disconnect("late disconnect"));
            assert_eq!(state.phase(), terminal);
            assert!(state.may_close());
            assert!(!state.request_start(true));
            assert!(!state.request_cancel());
            assert!(!state.reset_demo());
        }
    }

    #[test]
    fn lost_channel_or_delivery_is_unknown_in_every_nonterminal_phase() {
        for phase in [
            UiPhase::Ready,
            UiPhase::Preparing,
            UiPhase::Installing,
            UiPhase::Cancelling,
            UiPhase::Finalizing,
        ] {
            let mut state = UiState::new(true);
            state.receive(snapshot(phase));
            assert!(state.disconnect("result not confirmed"));
            assert!(state.disconnected());
            assert_eq!(state.phase(), UiPhase::Unknown);
            assert_eq!(state.snapshot().detail, "result not confirmed");
            assert!(state.may_close());
            assert!(!state.request_start(true));
            assert!(!state.receive(snapshot(UiPhase::Succeeded)));
            assert!(!state.disconnect("replacement"));
            assert_eq!(state.snapshot().detail, "result not confirmed");
        }
    }

    #[test]
    fn failed_start_or_cancel_delivery_cannot_be_masked_by_pending_intent() {
        for cancel in [false, true] {
            let mut state = UiState::new(true);
            assert!(state.request_start(true));
            if cancel {
                assert!(state.request_cancel());
            }
            assert!(state.disconnect("command delivery failed"));
            assert_eq!(state.phase(), UiPhase::Unknown);
            assert!(!state.awaiting_start());
            assert!(!state.request_start(true));
            assert!(!state.request_cancel());
            assert!(!state.receive(snapshot(UiPhase::Succeeded)));
            assert_eq!(state.snapshot().detail, "command delivery failed");
        }
    }

    #[test]
    fn connected_operations_cannot_advance_or_reset_using_demo_actions() {
        let mut state = UiState::new(true);
        state.request_start(true);
        for _ in 0..30 {
            assert!(!state.advance_demo());
        }
        assert_eq!(state.phase(), UiPhase::Preparing);
        assert!(!state.reset_demo());
        state.disconnect("unknown");
        assert!(!state.reset_demo());
        assert_eq!(state.phase(), UiPhase::Unknown);
    }

    #[test]
    fn demo_completes_only_on_its_explicit_ticks_and_resets_after_terminal() {
        let mut state = UiState::new(false);
        assert!(!state.advance_demo());
        assert!(!state.receive(snapshot(UiPhase::Succeeded)));
        assert!(state.request_start(true));
        assert!(!state.reset_demo());
        assert!(state.advance_demo());
        for _ in 0..15 {
            assert!(state.advance_demo());
        }
        assert_eq!(state.phase(), UiPhase::Finalizing);
        assert_eq!(state.snapshot().completed, 100);
        assert!(!state.request_cancel());
        assert!(state.advance_demo());
        assert_eq!(state.phase(), UiPhase::Succeeded);
        assert!(!state.advance_demo());
        assert!(state.reset_demo());
        assert_eq!(state.phase(), UiPhase::Ready);
        assert!(state.request_start(true));
        assert!(state.request_cancel());
        assert_eq!(state.phase(), UiPhase::Cancelling);
        assert!(state.advance_demo());
        assert_eq!(state.phase(), UiPhase::Cancelled);
        assert!(state.reset_demo());
    }
}
