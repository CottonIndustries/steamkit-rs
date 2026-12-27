//! Tracks pending requests and completes them when their response arrives.
//!
//! The awaitable job types live in [`crate::types::job_id`]; this module owns
//! the registry that completes, heartbeats, times out and cancels in-flight
//! jobs, and re-exports the job types.
//!
//! A posted callback goes both to the callback queue and to the job waiting for
//! it. A `Box` can't have two owners, so the manager gives the job a clone of
//! the concrete callback and the queue keeps the original.

use std::any::TypeId;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::error::SteamError;
use crate::types::job_id::JobID;

use super::callback_mgr::callback_msg::CallbackMsg;

pub use crate::types::job_id::{
    AsyncJob, AsyncJobMultiple, JobHandle, JobReceiver, MultiJobReceiver, ResultSet,
    TypedJobReceiver,
};

/// How long a job waits for its response by default.
pub(crate) const DEFAULT_JOB_TIMEOUT: Duration = Duration::from_secs(10);

/// How much a heartbeat from Steam extends a job's timeout.
pub(crate) const JOB_HEARTBEAT_EXTENSION: Duration = Duration::from_secs(10);

/// How often the manager checks for timed out jobs.
pub(crate) const JOB_TIMEOUT_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// The most callbacks a multi-result job retains. Steam answers a PICS request
/// with one response per requested product, so this matches the PICS product
/// budget (16_384) so a legitimate library-wide request is not cut off here
/// while a hostile CM's retained results stay bounded.
pub(crate) const MAX_RESULTS_PER_JOB: usize = 16_384;

/// The most times a peer may extend a job's deadline, each time by
/// [`JOB_HEARTBEAT_EXTENSION`], so a 10 second job can be kept alive for at
/// most 100 extra seconds.
pub(crate) const MAX_HEARTBEAT_EXTENSIONS_PER_JOB: u32 = 10;

/// The awaiting side of a multi-result job.
pub type MultiJobHandle<T> = AsyncJobMultiple<T>;

/// The set of callback results of a multi-result job.
pub type JobResultSet<T> = ResultSet<T>;

/// What a multi-result job's finish condition decides for one callback.
#[derive(Debug)]
pub(crate) enum MultiResultAction {
    /// Retain the callback and keep waiting for more results.
    Continue,
    /// Retain the callback and complete the job with the retained results.
    Complete,
    /// Fail the job with this error without cloning or retaining the callback.
    Fail(SteamError),
}

/// The outcome a multi-result job delivers when it completes.
enum MultiOutcome {
    /// The job completed with the accumulated results.
    Results {
        /// The accumulated callbacks.
        results: Vec<Box<dyn CallbackMsg>>,
        /// Whether the finish condition of the job was met.
        complete: bool,
        /// Whether the job failed because Steam reported a remote failure.
        failed: bool,
    },
    /// The job failed.
    Error(SteamError),
}

/// The completion channel of a multi-result job.
type MultiCompleter = Box<dyn FnOnce(MultiOutcome) + Send + Sync>;

/// The completion channel of a tracked job.
enum Completer {
    /// A job that completes with a single callback.
    Single(Mutex<Option<oneshot::Sender<Result<Box<dyn CallbackMsg>, SteamError>>>>),
    /// A job that completes with a set of callbacks.
    Multiple(Mutex<Option<MultiCompleter>>),
}

impl Completer {
    /// Delivers the callback of a single-result job.
    fn complete_single(&self, callback: Box<dyn CallbackMsg>) {
        let Self::Single(sender) = self else {
            return;
        };

        if let Some(sender) = sender.lock().take() {
            let _ = sender.send(Ok(callback));
        }
    }

    /// Delivers the results of a multi-result job.
    fn complete_multiple(&self, results: Vec<Box<dyn CallbackMsg>>, complete: bool, failed: bool) {
        let Self::Multiple(completer) = self else {
            return;
        };

        if let Some(completer) = completer.lock().take() {
            completer(MultiOutcome::Results {
                results,
                complete,
                failed,
            });
        }
    }

    /// Fails the job with the given error.
    fn fail(&self, error: SteamError) {
        match self {
            Self::Single(sender) => {
                if let Some(sender) = sender.lock().take() {
                    let _ = sender.send(Err(error));
                }
            }
            Self::Multiple(completer) => {
                if let Some(completer) = completer.lock().take() {
                    completer(MultiOutcome::Error(error));
                }
            }
        }
    }
}

/// The state of a single tracked job.
struct JobEntry {
    type_id: TypeId,
    clone_callback: fn(&dyn CallbackMsg) -> Option<Box<dyn CallbackMsg>>,
    completer: Completer,
    timeout: Arc<Mutex<Duration>>,
    started: Instant,
    finish_condition:
        Mutex<Option<Arc<dyn Fn(&dyn CallbackMsg) -> MultiResultAction + Send + Sync>>>,
    results: Mutex<Vec<Box<dyn CallbackMsg>>>,
    extensions: AtomicU32,
}

impl JobEntry {
    fn new(
        type_id: TypeId,
        clone_callback: fn(&dyn CallbackMsg) -> Option<Box<dyn CallbackMsg>>,
        timeout: Arc<Mutex<Duration>>,
        completer: Completer,
    ) -> Self {
        Self {
            type_id,
            clone_callback,
            completer,
            timeout,
            started: Instant::now(),
            finish_condition: Mutex::new(None),
            results: Mutex::new(Vec::new()),
            extensions: AtomicU32::new(0),
        }
    }

    fn heartbeat(&self) {
        // A peer can extend a job's deadline only a bounded number of times,
        // so a heartbeat storm cannot keep a job (and its results) alive
        // forever.
        let mut current = self.extensions.load(Ordering::Relaxed);
        loop {
            if current >= MAX_HEARTBEAT_EXTENSIONS_PER_JOB {
                return;
            }

            match self.extensions.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }

        let mut timeout = self.timeout.lock();
        *timeout += JOB_HEARTBEAT_EXTENSION;
    }

    fn is_timedout(&self) -> bool {
        self.started.elapsed() >= *self.timeout.lock()
    }

    fn timeout(&self) -> Duration {
        *self.timeout.lock()
    }
}

impl fmt::Debug for JobEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobEntry")
            .field("type_id", &self.type_id)
            .field("timeout", &self.timeout())
            .field("elapsed", &self.started.elapsed())
            .finish()
    }
}

/// The state shared by an [`AsyncJobManager`] and its timeout task.
struct AsyncJobManagerInner {
    jobs: DashMap<JobID, Arc<JobEntry>>,
}

impl fmt::Debug for AsyncJobManagerInner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncJobManagerInner")
            .field("jobs", &self.jobs.len())
            .finish()
    }
}

/// Tracks the jobs waiting for a response from Steam. Handlers use it to await
/// their requests.
pub struct AsyncJobManager {
    inner: Arc<AsyncJobManagerInner>,
    timeouts_enabled: AtomicBool,
    timeout_task: Mutex<Option<JoinHandle<()>>>,
}

impl Default for AsyncJobManager {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for AsyncJobManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AsyncJobManager")
            .field("inner", &self.inner)
            .field(
                "timeouts_enabled",
                &self.timeouts_enabled.load(Ordering::SeqCst),
            )
            .finish()
    }
}

impl AsyncJobManager {
    /// Creates an empty job manager.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(AsyncJobManagerInner {
                jobs: DashMap::new(),
            }),
            timeouts_enabled: AtomicBool::new(false),
            timeout_task: Mutex::new(None),
        }
    }

    /// The number of jobs that are currently tracked.
    pub(crate) fn tracked_job_count(&self) -> usize {
        self.inner.jobs.len()
    }

    /// Tracks a job that completes with a single callback.
    pub fn start_job<T>(&self, job_id: JobID) -> AsyncJob<T>
    where
        T: CallbackMsg + Clone + 'static,
    {
        let mut job = AsyncJob::<T>::new(job_id);
        let sender = job.take_sender();
        let timeout = job.timeout_handle();

        let entry = Arc::new(JobEntry::new(
            TypeId::of::<T>(),
            clone_callback_of::<T>,
            timeout,
            Completer::Single(Mutex::new(sender)),
        ));

        self.inner.jobs.insert(job_id, entry);

        job
    }

    /// Tracks a job that completes once `finish_condition` returns `true`.
    pub fn start_job_multiple<T>(
        &self,
        job_id: JobID,
        mut finish_condition: impl FnMut(&T) -> bool + Send + Sync + 'static,
    ) -> MultiJobHandle<T>
    where
        T: CallbackMsg + Clone + 'static,
    {
        self.start_job_multiple_with_action(job_id, move |callback| {
            if finish_condition(callback) {
                MultiResultAction::Complete
            } else {
                MultiResultAction::Continue
            }
        })
    }

    /// Like [`Self::start_job_multiple`], but the finish condition can also
    /// fail the job and reject the offending callback instead of retaining it.
    pub(crate) fn start_job_multiple_with_action<T>(
        &self,
        job_id: JobID,
        finish_condition: impl FnMut(&T) -> MultiResultAction + Send + Sync + 'static,
    ) -> MultiJobHandle<T>
    where
        T: CallbackMsg + Clone + 'static,
    {
        let finish_condition = Arc::new(Mutex::new(finish_condition));

        let manager_condition = {
            let finish_condition = Arc::clone(&finish_condition);

            Arc::new(move |callback: &dyn CallbackMsg| {
                match callback.as_any().downcast_ref::<T>() {
                    Some(typed) => {
                        let mut guard = finish_condition.lock();
                        let condition = &mut *guard;
                        condition(typed)
                    }
                    None => MultiResultAction::Continue,
                }
            })
        };

        let job_condition = {
            let finish_condition = Arc::clone(&finish_condition);

            move |typed: &T| {
                let mut guard = finish_condition.lock();
                let condition = &mut *guard;
                matches!(condition(typed), MultiResultAction::Complete)
            }
        };

        let mut job = AsyncJobMultiple::<T>::new(job_id, job_condition);
        let sender = job.take_sender();
        let timeout = job.timeout_handle();

        let completer: MultiCompleter = Box::new(move |outcome| {
            let Some(sender) = sender else {
                return;
            };

            let result = match outcome {
                MultiOutcome::Results {
                    results,
                    complete,
                    failed,
                } => {
                    let typed: Vec<T> = results.into_iter().filter_map(downcast_box::<T>).collect();

                    Ok(ResultSet {
                        complete,
                        failed,
                        results: Some(typed),
                    })
                }
                MultiOutcome::Error(error) => Err(error),
            };

            let _ = sender.send(result);
        });

        let entry = Arc::new(JobEntry::new(
            TypeId::of::<T>(),
            clone_callback_of::<T>,
            timeout,
            Completer::Multiple(Mutex::new(Some(completer))),
        ));

        *entry.finish_condition.lock() = Some(manager_condition);

        self.inner.jobs.insert(job_id, entry);

        job
    }

    /// Whether a job with this id is currently tracked.
    pub fn is_job_pending(&self, job_id: JobID) -> bool {
        self.inner.jobs.contains_key(&job_id)
    }

    /// Hands a callback to the job waiting for it. Ignored if no job with that
    /// id is tracked.
    ///
    /// A callback of the wrong type fails only its job with
    /// [`SteamError::Malformed`]; the session stays up, so this always returns
    /// `false` (the return type is kept for API compatibility).
    pub fn try_complete_job(&self, job_id: JobID, callback: &dyn CallbackMsg) -> bool {
        let Some(entry) = self
            .inner
            .jobs
            .get(&job_id)
            .map(|tracked| Arc::clone(tracked.value()))
        else {
            return false;
        };

        let finish_condition = entry.finish_condition.lock().clone();

        match finish_condition {
            None => {
                if entry.type_id != callback.as_any().type_id() {
                    tracing::debug!(
                        job_id = job_id.value(),
                        "callback type does not match the expected type of the job; failing only this job"
                    );

                    entry.completer.fail(SteamError::Malformed(format!(
                        "callback type {:?} does not match the expected type of job {}",
                        callback.as_any().type_id(),
                        job_id.value()
                    )));

                    self.inner.jobs.remove(&job_id);

                    // The mismatched job is failed and removed; the session
                    // itself stays up for the other pending jobs.
                    return false;
                }

                if let Some(copy) = (entry.clone_callback)(callback) {
                    entry.completer.complete_single(copy);
                }

                self.inner.jobs.remove(&job_id);
            }
            Some(condition) => {
                // A callback of another type cannot answer this job and must
                // neither be retained nor extend its deadline.
                if entry.type_id != callback.as_any().type_id() {
                    tracing::debug!(
                        job_id = job_id.value(),
                        "callback type does not match the expected type of the multi-result job; ignoring"
                    );
                    return false;
                }

                let finished = match condition(callback) {
                    MultiResultAction::Continue => false,
                    MultiResultAction::Complete => true,
                    MultiResultAction::Fail(error) => {
                        // The callback that failed the job is neither cloned nor
                        // added to the result set.
                        entry.completer.fail(error);
                        self.inner.jobs.remove(&job_id);
                        return false;
                    }
                };

                if let Some(copy) = (entry.clone_callback)(callback) {
                    let mut results = entry.results.lock();

                    if results.len() >= MAX_RESULTS_PER_JOB {
                        drop(results);
                        drop(copy);
                        self.inner.jobs.remove(&job_id);
                        entry.completer.fail(SteamError::Malformed(format!(
                            "job {} exceeded {MAX_RESULTS_PER_JOB} results",
                            job_id.value()
                        )));

                        return false;
                    }

                    results.push(copy);
                }

                if finished {
                    let results = std::mem::take(&mut *entry.results.lock());
                    entry.completer.complete_multiple(results, true, false);
                    self.inner.jobs.remove(&job_id);
                } else {
                    entry.heartbeat();
                }
            }
        }

        false
    }

    /// Extends a job's timeout (Steam sent a heartbeat for it).
    pub fn heartbeat_job(&self, job_id: JobID) {
        if let Some(entry) = self.inner.jobs.get(&job_id) {
            entry.heartbeat();
        }
    }

    /// Fails a job because Steam reported an error for it.
    pub fn fail_job(&self, job_id: JobID) {
        let Some((_, entry)) = self.inner.jobs.remove(&job_id) else {
            return;
        };

        let results = std::mem::take(&mut *entry.results.lock());

        if results.is_empty() {
            entry.completer.fail(SteamError::JobFailed);
        } else {
            entry.completer.complete_multiple(results, false, true);
        }
    }

    /// Cancels and drops every tracked job.
    pub fn cancel_pending_jobs(&self) {
        let entries: Vec<Arc<JobEntry>> = self
            .inner
            .jobs
            .iter()
            .map(|tracked| Arc::clone(tracked.value()))
            .collect();
        self.inner.jobs.clear();

        for entry in entries {
            let results = std::mem::take(&mut *entry.results.lock());

            if results.is_empty() {
                entry.completer.fail(SteamError::Cancelled);
            } else {
                entry.completer.complete_multiple(results, false, false);
            }
        }
    }

    /// Turns the periodic timeout check on or off.
    pub fn set_timeouts_enabled(&self, enable: bool) {
        self.timeouts_enabled.store(enable, Ordering::SeqCst);

        if enable {
            self.start_timeout_task();
        } else {
            self.stop_timeout_task();
        }
    }

    /// Whether the periodic timeout check is running.
    pub(crate) fn timeouts_enabled(&self) -> bool {
        self.timeouts_enabled.load(Ordering::SeqCst)
    }

    /// Cancels and drops every job that has timed out.
    pub fn cancel_timed_out_jobs(&self) {
        cancel_timed_out_jobs(&self.inner);
    }

    fn start_timeout_task(&self) {
        let mut task = self.timeout_task.lock();
        if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return;
        }

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };

        let inner = Arc::downgrade(&self.inner);

        *task = Some(handle.spawn(async move {
            let mut interval = tokio::time::interval(JOB_TIMEOUT_CHECK_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                interval.tick().await;

                let Some(inner) = inner.upgrade() else {
                    break;
                };

                cancel_timed_out_jobs(&inner);
            }
        }));
    }

    fn stop_timeout_task(&self) {
        let mut task = self.timeout_task.lock();
        if let Some(handle) = task.take() {
            handle.abort();
        }
    }
}

/// Cancels every job of the given manager that has timed out.
fn cancel_timed_out_jobs(inner: &AsyncJobManagerInner) {
    let timed_out: Vec<JobID> = inner
        .jobs
        .iter()
        .filter(|tracked| tracked.value().is_timedout())
        .map(|tracked| *tracked.key())
        .collect();

    for job_id in timed_out {
        let Some((_, entry)) = inner.jobs.remove(&job_id) else {
            continue;
        };

        let results = std::mem::take(&mut *entry.results.lock());

        if results.is_empty() {
            entry.completer.fail(SteamError::Timeout(entry.timeout()));
        } else {
            entry.completer.complete_multiple(results, false, false);
        }
    }
}

/// Clones the concrete callback so the job and the callback queue can each
/// own one.
fn clone_callback_of<T: CallbackMsg + Clone + 'static>(
    callback: &dyn CallbackMsg,
) -> Option<Box<dyn CallbackMsg>> {
    callback
        .as_any()
        .downcast_ref::<T>()
        .map(|typed| Box::new(typed.clone()) as Box<dyn CallbackMsg>)
}

/// Downcasts a callback message to the concrete callback type.
fn downcast_box<T: CallbackMsg + 'static>(callback: Box<dyn CallbackMsg>) -> Option<T> {
    // `CallbackMsg: Any`, so upcast to `dyn Any` and downcast from there.
    let any: Box<dyn std::any::Any> = callback;
    any.downcast::<T>().ok().map(|typed| *typed)
}

#[cfg(test)]
mod tests {
    use std::any::Any;
    use std::sync::atomic::AtomicUsize;

    use crate::steam::steam_client::callback_mgr::callback_msg::CallbackMsgBase;

    use super::*;

    #[derive(Clone, Debug)]
    struct TestCallback {
        base: CallbackMsgBase,
    }

    impl TestCallback {
        fn new(job_id: JobID) -> Self {
            Self {
                base: CallbackMsgBase::with_job_id(job_id),
            }
        }
    }

    impl CallbackMsg for TestCallback {
        fn job_id(&self) -> JobID {
            self.base.job_id()
        }

        fn set_job_id(&mut self, id: JobID) {
            self.base.set_job_id(id);
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[derive(Clone, Debug)]
    struct OtherCallback {
        base: CallbackMsgBase,
    }

    impl OtherCallback {
        fn new(job_id: JobID) -> Self {
            Self {
                base: CallbackMsgBase::with_job_id(job_id),
            }
        }
    }

    impl CallbackMsg for OtherCallback {
        fn job_id(&self) -> JobID {
            self.base.job_id()
        }

        fn set_job_id(&mut self, id: JobID) {
            self.base.set_job_id(id);
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    fn entry_started_before(started: Instant, timeout: Duration) -> JobEntry {
        let (sender, _receiver) = oneshot::channel();
        let completer = Completer::Single(Mutex::new(Some(sender)));
        let mut entry = JobEntry::new(
            TypeId::of::<TestCallback>(),
            clone_callback_of::<TestCallback>,
            Arc::new(Mutex::new(timeout)),
            completer,
        );
        entry.started = started;
        entry
    }

    #[test]
    fn is_job_pending_tracks_started_and_finished_jobs() {
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(10);
        assert!(!manager.is_job_pending(job_id));

        let _job = manager.start_job::<TestCallback>(job_id);
        assert!(manager.is_job_pending(job_id));

        let callback = TestCallback::new(job_id);
        assert!(!manager.try_complete_job(job_id, &callback));
        assert!(!manager.is_job_pending(job_id));
    }

    #[tokio::test]
    async fn single_result_type_mismatch_fails_only_its_job() {
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(11);
        let job = manager.start_job::<TestCallback>(job_id);
        let task = job.to_task();

        let callback = OtherCallback::new(job_id);
        assert!(!manager.try_complete_job(job_id, &callback));
        assert!(!manager.is_job_pending(job_id));

        match task.wait().await {
            Err(SteamError::Malformed(_)) => {}
            other => panic!("the job must fail with Malformed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn multi_result_job_fails_once_the_result_cap_is_exceeded() {
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(12);
        let job = manager.start_job_multiple::<TestCallback>(job_id, |_| false);
        let task = job.to_task();

        for _ in 0..MAX_RESULTS_PER_JOB {
            let callback = TestCallback::new(job_id);
            assert!(!manager.try_complete_job(job_id, &callback));
        }

        assert!(
            manager.is_job_pending(job_id),
            "the job is still tracked at the result cap"
        );

        let callback = TestCallback::new(job_id);
        assert!(!manager.try_complete_job(job_id, &callback));
        assert!(
            !manager.is_job_pending(job_id),
            "the job is removed once the result cap is exceeded"
        );

        match task.wait().await {
            Err(SteamError::Malformed(message)) => {
                assert!(message.contains("exceeded"), "unexpected error: {message}");
            }
            other => panic!("the job must fail with Malformed at the result cap, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn multi_result_job_accepts_more_than_1024_results() {
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(15);
        let mut remaining = 2048usize;
        let job = manager.start_job_multiple::<TestCallback>(job_id, move |_| {
            remaining -= 1;
            remaining == 0
        });
        let task = job.to_task();

        for _ in 0..2048 {
            let callback = TestCallback::new(job_id);
            assert!(!manager.try_complete_job(job_id, &callback));
        }

        assert!(!manager.is_job_pending(job_id));
        let result = task.wait().await.expect("the job completes");
        assert!(result.complete);
        assert_eq!(2048, result.results.expect("results are present").len());
    }

    #[test]
    fn heartbeats_stop_extending_the_deadline_after_the_budget() {
        let timeout = Duration::from_secs(10);
        let max_extended = timeout + JOB_HEARTBEAT_EXTENSION * MAX_HEARTBEAT_EXTENSIONS_PER_JOB;
        let started = Instant::now()
            .checked_sub(max_extended + Duration::from_secs(1))
            .expect("the system clock has been running for more than two minutes");
        let entry = entry_started_before(started, timeout);

        for _ in 0..(MAX_HEARTBEAT_EXTENSIONS_PER_JOB * 3) {
            entry.heartbeat();
        }

        assert_eq!(max_extended, entry.timeout());
        assert!(
            entry.is_timedout(),
            "heartbeats past the budget must not keep the job alive"
        );
    }

    #[test]
    fn heartbeat_job_respects_the_extension_budget() {
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(13);
        let mut job = manager.start_job::<TestCallback>(job_id);
        job.set_timeout(Duration::from_secs(10));

        for _ in 0..(MAX_HEARTBEAT_EXTENSIONS_PER_JOB * 5) {
            manager.heartbeat_job(job_id);
        }

        let entry = manager
            .inner
            .jobs
            .get(&job_id)
            .map(|tracked| Arc::clone(tracked.value()))
            .expect("the job is tracked");
        assert_eq!(
            Duration::from_secs(10) + JOB_HEARTBEAT_EXTENSION * MAX_HEARTBEAT_EXTENSIONS_PER_JOB,
            entry.timeout()
        );
    }

    #[tokio::test]
    async fn multi_result_wrong_type_callback_neither_completes_nor_extends_the_job() {
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(14);
        let job = manager.start_job_multiple::<TestCallback>(job_id, |_| true);
        let task = job.to_task();

        let wrong = OtherCallback::new(job_id);
        assert!(!manager.try_complete_job(job_id, &wrong));
        assert!(manager.is_job_pending(job_id));

        let entry = manager
            .inner
            .jobs
            .get(&job_id)
            .map(|tracked| Arc::clone(tracked.value()))
            .expect("the job is tracked");
        assert_eq!(DEFAULT_JOB_TIMEOUT, entry.timeout());
        drop(entry);

        let callback = TestCallback::new(job_id);
        assert!(!manager.try_complete_job(job_id, &callback));
        let result = task
            .wait()
            .await
            .expect("the job still completes with the right callback");
        assert!(result.complete);
    }

    #[derive(Debug)]
    struct TrackedCallback {
        base: CallbackMsgBase,
        clones: Arc<AtomicUsize>,
    }

    impl TrackedCallback {
        fn new(job_id: JobID, clones: Arc<AtomicUsize>) -> Self {
            Self {
                base: CallbackMsgBase::with_job_id(job_id),
                clones,
            }
        }
    }

    impl Clone for TrackedCallback {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::Relaxed);
            Self {
                base: self.base.clone(),
                clones: Arc::clone(&self.clones),
            }
        }
    }

    impl CallbackMsg for TrackedCallback {
        fn job_id(&self) -> JobID {
            self.base.job_id()
        }

        fn set_job_id(&mut self, id: JobID) {
            self.base.set_job_id(id);
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn as_any_mut(&mut self) -> &mut dyn Any {
            self
        }
    }

    #[tokio::test]
    async fn multi_result_fail_action_fails_without_cloning_the_offending_callback() {
        let clones = Arc::new(AtomicUsize::new(0));
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(16);
        let mut seen = 0usize;
        let job = manager.start_job_multiple_with_action::<TrackedCallback>(job_id, move |_| {
            seen += 1;
            if seen == 3 {
                MultiResultAction::Fail(SteamError::Malformed("offending callback".to_string()))
            } else {
                MultiResultAction::Continue
            }
        });
        let task = job.to_task();

        for _ in 0..2 {
            let callback = TrackedCallback::new(job_id, Arc::clone(&clones));
            assert!(!manager.try_complete_job(job_id, &callback));
            assert!(manager.is_job_pending(job_id));
        }
        assert_eq!(2, clones.load(Ordering::Relaxed));

        let offender = TrackedCallback::new(job_id, Arc::clone(&clones));
        assert!(!manager.try_complete_job(job_id, &offender));
        assert!(!manager.is_job_pending(job_id));
        assert_eq!(
            2,
            clones.load(Ordering::Relaxed),
            "the callback that fails the job must not be cloned into the result set"
        );

        match task.wait().await {
            Err(SteamError::Malformed(message)) => {
                assert_eq!("offending callback", message);
            }
            other => panic!("the job must fail with Malformed, got: {other:?}"),
        }
    }

    #[tokio::test]
    async fn multi_result_complete_action_retains_the_final_callback() {
        let clones = Arc::new(AtomicUsize::new(0));
        let manager = AsyncJobManager::new();
        let job_id = JobID::from_value(17);
        let job = manager.start_job_multiple_with_action::<TrackedCallback>(job_id, |_| {
            MultiResultAction::Complete
        });
        let task = job.to_task();

        let callback = TrackedCallback::new(job_id, Arc::clone(&clones));
        assert!(!manager.try_complete_job(job_id, &callback));
        assert!(!manager.is_job_pending(job_id));
        assert_eq!(1, clones.load(Ordering::Relaxed));

        let result = task.wait().await.expect("the job completes");
        assert!(result.complete);
        assert!(!result.failed);
        assert_eq!(1, result.results.expect("results are present").len());
    }
}
