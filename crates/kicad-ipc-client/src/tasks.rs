//! Long-running KiCad asynchronous IPC task status polling on
//! [`crate::Client`].

use std::{
    thread,
    time::{Duration, Instant},
};

use kicad_ipc_proto as proto;
use proto::kiapi::common::{
    ApiStatusCode,
    tasks::{GetTaskStatus, StartTaskResponse, TaskState, TaskStatusResponse, TaskToken},
};

use crate::{Client, Error, Result};

const TASK_POLL_INTERVAL: Duration = Duration::from_millis(100);
const POLL_RPC_MARGIN: Duration = Duration::from_millis(100);

/// Outcome of a single polling attempt inside [`Client::poll_until_deadline`].
pub(crate) enum PollOutcome<T> {
    Ready(T),
    Pending,
}

impl Client {
    fn task_status(&mut self, token: &TaskToken) -> Result<TaskStatusResponse> {
        self.request(&GetTaskStatus {
            token: Some(token.clone()),
        })
    }

    /// Polls task status until `token` completes, fails, is cancelled, or
    /// `max_wait` elapses.
    ///
    /// KiCad rejects non-task commands with `AS_BUSY` while a background task
    /// is active; always wait for the task to reach a terminal state before
    /// issuing further editor requests.
    pub(crate) fn wait_for_task(
        &mut self,
        token: &TaskToken,
        operation: &str,
        max_wait: Duration,
    ) -> Result<()> {
        let context = format!("KiCad {operation} task to finish");
        self.poll_until_deadline(
            max_wait,
            TASK_POLL_INTERVAL,
            &context,
            |client| match client.task_status(token) {
                Ok(status) => match status.state() {
                    TaskState::TsCompleted => Ok(PollOutcome::Ready(())),
                    TaskState::TsRunning => Ok(PollOutcome::Pending),
                    state @ (TaskState::TsFailed
                    | TaskState::TsCancelled
                    | TaskState::TsUnknown) => {
                        let detail = status.error_message.trim();
                        let message = if detail.is_empty() {
                            state.as_str_name().to_owned()
                        } else {
                            detail.to_owned()
                        };
                        Err(Error::Task {
                            operation: operation.to_owned(),
                            state,
                            message,
                        })
                    }
                },
                Err(Error::Api {
                    code: ApiStatusCode::AsBusy | ApiStatusCode::AsNotReady,
                    ..
                }) => Ok(PollOutcome::Pending),
                Err(err) => Err(err),
            },
        )
    }

    /// Repeatedly invokes `poll` until it returns [`PollOutcome::Ready`], an
    /// error, or `timeout` elapses, bounding each RPC's socket timeout to the
    /// remaining budget. When polls return `Pending` until the deadline, the
    /// healthy socket stays connected; a blocked RPC that times out still
    /// drops the socket per REQ0 no-retry semantics.
    pub(crate) fn poll_until_deadline<T>(
        &mut self,
        timeout: Duration,
        poll_interval: Duration,
        context: &str,
        mut poll: impl FnMut(&mut Self) -> Result<PollOutcome<T>>,
    ) -> Result<T> {
        let Some(deadline) = Instant::now().checked_add(timeout) else {
            return Err(Error::InvalidArgument(format!(
                "{context} timeout overflow"
            )));
        };
        let half_timeout = timeout.checked_div(2).unwrap_or_default();
        let effective_interval = poll_interval
            .min(half_timeout)
            .max(Duration::from_millis(1));
        let reserve = POLL_RPC_MARGIN
            .min(timeout.checked_div(3).unwrap_or_default())
            .max(Duration::from_millis(1));
        let base_timeout = self.timeout();
        let timeout_err = || Error::Timeout(format!("timed out waiting for {context}"));

        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining < Duration::from_millis(1) {
                return Err(timeout_err());
            }
            let deadline_bounded = remaining <= base_timeout;
            let probe_timeout = remaining.min(base_timeout);
            match self.with_timeout(probe_timeout, &mut poll) {
                Ok(PollOutcome::Ready(value)) => return Ok(value),
                Ok(PollOutcome::Pending) => {}
                Err(Error::Transport(nng::Error::TimedOut))
                    if deadline_bounded || Instant::now() >= deadline =>
                {
                    return Err(timeout_err());
                }
                Err(err) => return Err(err),
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining <= reserve {
                return Err(timeout_err());
            }
            let sleep_for = effective_interval.min(remaining.saturating_sub(reserve));
            thread::sleep(sleep_for);
        }
    }
}

pub(crate) fn validate_task_timeout(operation: &str, max_wait: Duration) -> Result<()> {
    if max_wait < Duration::from_millis(1) {
        return Err(Error::InvalidArgument(format!(
            "{operation} max_wait must be at least 1 ms"
        )));
    }
    if Instant::now().checked_add(max_wait).is_none() {
        return Err(Error::InvalidArgument(format!(
            "{operation} timeout overflow"
        )));
    }
    Ok(())
}

pub(crate) fn extract_task_token(operation: &str, reply: StartTaskResponse) -> Result<TaskToken> {
    reply
        .token
        .filter(|t| !t.value.is_empty())
        .ok_or_else(|| Error::Response(format!("missing task token in {operation} response")))
}
