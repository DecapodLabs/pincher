//! Serialize mutations of each persisted run, including across runtime instances.
//! The registry is only locked to change ownership. Never hold it across a tool,
//! model request, filesystem checkpoint or Decapod call.

use super::{ResourceMeterAccumulator, RuntimeActionError};
use anyhow::Result;
use std::collections::HashMap;
use std::fs::{self, File};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Notify;

#[derive(Clone)]
pub(super) enum Interrupt {
    Pause(Option<String>),
    Cancel,
}

pub(super) type Meter = (Instant, Box<ResourceMeterAccumulator>);

pub(super) fn check_claim(
    bound: Option<u64>,
    required: bool,
    read_current: impl FnOnce() -> Option<u64>,
) -> Result<()> {
    let current = match bound {
        None => !required,
        Some(generation) => generation > 0 && read_current() == Some(generation),
    };
    if !current {
        return Err(RuntimeActionError::conflict(
            "COMPETING_SESSION_CONFLICT",
            "The run no longer has a confirmed task lease. Reopen the same task with a fresh claim and validate again.",
        ).into());
    }
    Ok(())
}

enum Phase {
    Writing,
    Executing,
    // The last checkpoint is complete and there are no outstanding tool effects.
    Waiting(Option<Meter>),
    Stopping(Interrupt),
}

struct Owner {
    // Keep the inode stable through interruption and handoff.
    lock: File,
    signal: Arc<Signal>,
    phase: Phase,
}

impl Drop for Owner {
    fn drop(&mut self) {
        // A concurrently spawned child can hold a duplicate until exec. Closing
        // our descriptor alone would leave the next request spuriously busy.
        let _ = self.lock.unlock();
    }
}

#[derive(Default)]
pub(super) struct Signal {
    pub cancelled: AtomicBool,
    pub wake: Notify,
}

impl Signal {
    fn stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.wake.notify_one();
    }
}

#[derive(Default, Clone)]
pub(super) struct Writers(Arc<Mutex<HashMap<PathBuf, Owner>>>);

pub(super) struct Writer {
    writers: Writers,
    path: PathBuf,
    pub signal: Arc<Signal>,
}

fn busy() -> anyhow::Error {
    RuntimeActionError::conflict(
        "RUN_BUSY",
        "A turn is already in progress. Wait for it to finish or pause it before sending a correction.",
    ).into()
}

impl Writers {
    pub fn acquire(&self, path: PathBuf) -> Result<Writer> {
        self.enter(path, None).map(|(writer, _)| writer)
    }

    pub fn enter(
        &self,
        path: PathBuf,
        interrupt: Option<Interrupt>,
    ) -> Result<(Writer, Option<Meter>)> {
        let signal = Arc::new(Signal::default());
        let lease = |signal| Writer {
            writers: self.clone(),
            path: path.clone(),
            signal,
        };
        let mut owners = self.0.lock().expect("run writers");
        if let Some(owner) = owners.get_mut(&path) {
            let request = interrupt.ok_or_else(busy)?;
            match &mut owner.phase {
                Phase::Waiting(saved) => {
                    // Revoke before loading the saved checkpoint. A late completion
                    // can neither append an event nor release its successor's lock.
                    owner.signal.stop();
                    owner.signal = signal.clone();
                    let meter = saved.take();
                    owner.phase = Phase::Writing;
                    return Ok((lease(signal), meter));
                }
                Phase::Writing => return Err(busy()),
                Phase::Executing | Phase::Stopping(_) => {
                    if matches!(owner.phase, Phase::Executing) {
                        owner.phase = Phase::Stopping(request);
                        owner.signal.stop();
                    }
                    return Err(RuntimeActionError::conflict(
                        "RUN_INTERRUPT_PENDING",
                        "Interruption requested. Wait for the current effect and checkpoint before continuing.",
                    ).into());
                }
            }
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(busy()),
            Err(fs::TryLockError::Error(e)) => return Err(e.into()),
        }
        owners.insert(
            path.clone(),
            Owner {
                lock,
                signal: signal.clone(),
                phase: Phase::Writing,
            },
        );
        Ok((lease(signal), None))
    }

    pub fn cancel_all(&self) {
        for owner in self.0.lock().expect("run writers").values() {
            owner.signal.stop();
        }
    }
}

impl Writer {
    fn replace_phase(&self, next: Phase) -> Result<Phase> {
        let mut owners = self.writers.0.lock().expect("run writers");
        let owner = owners
            .get_mut(&self.path)
            .filter(|entry| Arc::ptr_eq(&entry.signal, &self.signal))
            .ok_or_else(|| {
                RuntimeActionError::conflict("RUN_INTERRUPTED", "Run interrupted during inference.")
            })?;
        if matches!(owner.phase, Phase::Stopping(_)) && !matches!(next, Phase::Writing) {
            anyhow::bail!("run cancelled");
        }
        Ok(std::mem::replace(&mut owner.phase, next))
    }

    pub fn wait(&self, meter: Option<Meter>) -> Result<()> {
        self.replace_phase(Phase::Waiting(meter)).map(drop)
    }

    pub fn execute(&self) -> Result<()> {
        self.replace_phase(Phase::Executing).map(drop)
    }

    pub fn finish(&self) -> Result<Option<Interrupt>> {
        match self.replace_phase(Phase::Writing)? {
            Phase::Stopping(request) => Ok(Some(request)),
            _ => Ok(None),
        }
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let mut owners = self.writers.0.lock().expect("run writers");
        if owners
            .get(&self.path)
            .is_some_and(|entry| Arc::ptr_eq(&entry.signal, &self.signal))
        {
            owners.remove(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn error_code<T>(result: Result<T>) -> String {
        result
            .err()
            .expect("expected conflict")
            .downcast::<RuntimeActionError>()
            .unwrap()
            .code
    }

    #[test]
    fn a_missing_or_superseded_claim_never_adopts_the_live_generation() {
        check_claim(Some(1), true, || Some(1)).unwrap();
        check_claim(None, false, || panic!("unexpected legacy adoption")).unwrap();
        for (bound, current) in [
            (None, Some(2)),
            (Some(0), Some(0)),
            (Some(1), None),
            (Some(1), Some(2)),
        ] {
            assert_eq!(
                error_code(check_claim(bound, true, || current)),
                "COMPETING_SESSION_CONFLICT"
            );
        }
    }

    #[test]
    fn different_runtimes_cannot_fork_one_run_but_unrelated_runs_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.writer.lock");
        let first = Writers::default();
        let second = Writers::default();
        let owner = first.acquire(path.clone()).unwrap();
        assert_eq!(error_code(second.acquire(path.clone())), "RUN_BUSY");
        let _other = first.acquire(dir.path().join("other.writer.lock")).unwrap();
        drop(owner);
        second.acquire(path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn completed_writer_releases_lock_even_with_a_duplicate_descriptor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.writer.lock");
        let writers = Writers::default();
        let writer = writers.acquire(path.clone()).unwrap();
        let duplicate = writers.0.lock().unwrap()[&path].lock.try_clone().unwrap();
        let other = Writers::default();
        assert_eq!(error_code(other.acquire(path.clone())), "RUN_BUSY");
        drop(writer);
        let _successor = other.acquire(path.clone()).unwrap();
        drop(duplicate);
        assert_eq!(error_code(writers.acquire(path)), "RUN_BUSY");
    }

    #[test]
    fn an_interrupted_worker_cannot_append_or_release_its_successor() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.writer.lock");
        let writers = Writers::default();
        let owner = writers.acquire(path.clone()).unwrap();
        owner.wait(None).unwrap();
        let (replacement, _) = writers
            .enter(path.clone(), Some(Interrupt::Cancel))
            .unwrap();
        assert!(owner.signal.cancelled.load(Ordering::Acquire));
        assert_eq!(error_code(owner.execute()), "RUN_INTERRUPTED");
        assert_eq!(error_code(owner.finish()), "RUN_INTERRUPTED");
        drop(owner);
        assert_eq!(error_code(writers.acquire(path.clone())), "RUN_BUSY");
        drop(replacement);
        writers.acquire(path).unwrap();
    }

    #[test]
    fn a_pending_pause_signals_the_active_effect_and_preserves_final_checkpoint_ownership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.writer.lock");
        let writers = Writers::default();
        let owner = writers.acquire(path.clone()).unwrap();
        owner.execute().unwrap();
        let pause = Interrupt::Pause(Some("operator-request".into()));
        assert_eq!(
            error_code(writers.enter(path.clone(), Some(pause))),
            "RUN_INTERRUPT_PENDING"
        );
        assert!(owner.signal.cancelled.load(Ordering::Acquire));
        assert!(owner.wait(None).is_err());
        assert_eq!(
            error_code(writers.enter(path.clone(), Some(Interrupt::Cancel))),
            "RUN_INTERRUPT_PENDING"
        );
        assert!(
            matches!(owner.finish().unwrap(), Some(Interrupt::Pause(Some(id))) if id == "operator-request")
        );
        assert_eq!(error_code(writers.acquire(path.clone())), "RUN_BUSY");
        drop(owner);
        writers.acquire(path).unwrap();
    }
}
