use super::transport;
use anyhow::{Context, Result, bail, ensure};
use avelin_engine::EngineObserver;
use serde_json::{Value, json};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

struct State {
    cancelled: AtomicBool,
    error: Mutex<Option<String>>,
    stop: AtomicBool,
}
type SendRequest = (Value, mpsc::Sender<Result<(), String>>);

// Each progress frame waits for the pipe thread to write it. Only sample
// repeated, intermediate progress, never control messages or checkpoints.
#[derive(Default)]
struct ProgressCadence {
    last: Option<(String, u64, Instant)>,
}
impl ProgressCadence {
    fn should_send(&mut self, phase: &str, completed: u64, total: u64, now: Instant) -> bool {
        if total < 32 || !matches!(phase, "preparing" | "running" | "extracting") {
            self.last = None;
            return true;
        }
        if let Some((previous, count, when)) = &mut self.last
            && previous == phase
            && *count == total
        {
            if completed < total && now.duration_since(*when) < Duration::from_millis(50) {
                return false;
            }
            *when = now;
        } else {
            self.last = Some((phase.to_owned(), total, now));
        }
        true
    }
}

pub struct Observer {
    state: Arc<State>,
    sender: mpsc::SyncSender<SendRequest>,
    worker: Option<thread::JoinHandle<()>>,
    cadence: Option<ProgressCadence>,
}
impl Observer {
    pub fn new(mut connection: transport::Connection) -> Result<Self> {
        let state = Arc::new(State {
            cancelled: AtomicBool::new(false),
            error: Mutex::new(None),
            stop: AtomicBool::new(false),
        });
        let shared = state.clone();
        let (sender, receiver) = mpsc::sync_channel::<SendRequest>(16);
        let worker = thread::Builder::new()
            .name("avelin-engine-pipe".into())
            .spawn(move || {
                let result =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> io::Result<()> {
                        while !shared.stop.load(Ordering::Acquire) {
                            match receiver.recv_timeout(Duration::from_millis(5)) {
                                Ok((event, reply)) => {
                                    let result = connection.send(event);
                                    let _ = reply.send(
                                        result.as_ref().map(|_| ()).map_err(ToString::to_string),
                                    );
                                    result?;
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                            }
                            match connection.recv_timeout(Duration::ZERO) {
                                Ok(event) if event["kind"] == "cancel" => {
                                    if !shared.cancelled.swap(true, Ordering::AcqRel) {
                                        connection.send(json!({"kind":"cancel_received"}))?;
                                    }
                                }
                                Ok(_) => {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "unexpected coordinator command",
                                    ));
                                }
                                Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
                                Err(error) => return Err(error),
                            }
                        }
                        Ok(())
                    }));
                let error = match result {
                    Ok(Ok(())) => None,
                    Ok(Err(e)) => Some(e.to_string()),
                    Err(_) => Some("pipe worker panicked".into()),
                };
                if let Some(error) = error
                    && let Ok(mut slot) = shared.error.lock()
                {
                    *slot = Some(error);
                }
            })?;
        Ok(Self {
            state,
            sender,
            worker: Some(worker),
            cadence: None,
        })
    }
    pub fn enable_progress_coalescing(&mut self) {
        self.cadence = Some(ProgressCadence::default());
    }
    fn send(&self, event: Value) -> Result<()> {
        self.connected()?;
        let (reply, result) = mpsc::channel();
        self.sender
            .try_send((event, reply))
            .context("engine event queue unavailable")?;
        result
            .recv_timeout(Duration::from_secs(3))
            .context("engine event send timed out")?
            .map_err(anyhow::Error::msg)
    }
    fn connected(&self) -> Result<()> {
        let error = self
            .state
            .error
            .lock()
            .map_err(|_| anyhow::anyhow!("engine pipe state poisoned"))?;
        if let Some(error) = &*error {
            bail!("coordinator connection lost: {error}");
        }
        ensure!(
            self.worker
                .as_ref()
                .is_some_and(|thread| !thread.is_finished()),
            "engine pipe thread stopped"
        );
        Ok(())
    }
    pub fn finish(&self, code: i32, detail: &str) -> Result<()> {
        let result = match code {
            0 => "Succeeded",
            2 => "Cancelled",
            3 => "Failed",
            4 => "Unknown",
            _ => bail!("invalid terminal code"),
        };
        let detail: String = detail.chars().take(2048).collect();
        self.send(json!({"kind":"finish","result":result,"code":code,"detail":detail}))
    }
}
impl EngineObserver for Observer {
    fn progress(&mut self, phase: &str, completed: u64, total: u64) -> Result<()> {
        if let Some(cadence) = &mut self.cadence
            && !cadence.should_send(phase, completed, total, Instant::now())
        {
            return self.connected();
        }
        self.send(json!({"kind":"progress","phase":phase,"completed":completed,"total":total}))
    }
    fn checkpoint(&mut self) -> Result<bool> {
        self.connected()?;
        Ok(self.state.cancelled.load(Ordering::Acquire))
    }
}
impl Drop for Observer {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bursts_keep_phase_boundaries_and_completion() {
        let now = Instant::now();
        let mut cadence = ProgressCadence::default();
        assert!(cadence.should_send("preparing", 0, 10_000, now));
        assert!(!cadence.should_send("preparing", 0, 10_000, now));
        let sent: Vec<_> = (1..=10_000)
            .filter(|&n| cadence.should_send("extracting", n, 10_000, now))
            .collect();
        assert_eq!(sent, [1, 10_000]);
        for phase in ["finalizing", "cancelling", "cleanup_completed"] {
            assert!(cadence.should_send(phase, 0, 10_000, now));
        }
    }

    #[test]
    fn suppressed_progress_does_not_postpone_next_update() {
        let now = Instant::now();
        let mut cadence = ProgressCadence::default();
        assert!(cadence.should_send("running", 1, 100, now));
        assert!(!cadence.should_send("running", 2, 100, now + Duration::from_millis(49)));
        let later = now + Duration::from_millis(50);
        assert!(cadence.should_send("running", 3, 100, later));
        assert!(cadence.should_send("running", 3, 101, later));
        assert!(cadence.should_send("running", 1, 3, later));
        assert!(cadence.should_send("running", 2, 3, later));
    }
}
