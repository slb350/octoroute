//! Bounded priority semaphore supporting fail-fast and timed waiting without permit leaks.

use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::oneshot;

/// Scheduling priority assigned to a virtual route.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutePriority {
    Low,
    #[default]
    Normal,
    High,
}

/// Failure acquiring an in-flight permit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueAcquireError {
    /// No permit was available and waiting was disabled, full, or timed out.
    Busy,
}

struct QueueState {
    max_in_flight: usize,
    in_flight: usize,
    max_queue_depth: usize,
    high: VecDeque<oneshot::Sender<()>>,
    normal: VecDeque<oneshot::Sender<()>>,
    low: VecDeque<oneshot::Sender<()>>,
}

impl QueueState {
    fn total_queued(&self) -> usize {
        self.high.len() + self.normal.len() + self.low.len()
    }

    fn queue_mut(&mut self, priority: RoutePriority) -> &mut VecDeque<oneshot::Sender<()>> {
        match priority {
            RoutePriority::High => &mut self.high,
            RoutePriority::Normal => &mut self.normal,
            RoutePriority::Low => &mut self.low,
        }
    }

    fn pop_next_waiter(&mut self) -> Option<oneshot::Sender<()>> {
        self.high
            .pop_front()
            .or_else(|| self.normal.pop_front())
            .or_else(|| self.low.pop_front())
    }

    fn prune_closed(&mut self) {
        self.high.retain(|tx| !tx.is_closed());
        self.normal.retain(|tx| !tx.is_closed());
        self.low.retain(|tx| !tx.is_closed());
    }
}

struct SemaphoreInner {
    max_in_flight: usize,
    in_flight: AtomicUsize,
    state: Mutex<QueueState>,
}

/// Bounded concurrency semaphore with optional priority-ordered timed waiting.
#[derive(Clone)]
pub(crate) struct PrioritySemaphore {
    inner: Arc<SemaphoreInner>,
}

impl PrioritySemaphore {
    pub(crate) fn new(max_in_flight: usize, max_queue_depth: usize) -> Self {
        let max_in_flight = max_in_flight.max(1);
        Self {
            inner: Arc::new(SemaphoreInner {
                max_in_flight,
                in_flight: AtomicUsize::new(0),
                state: Mutex::new(QueueState {
                    max_in_flight,
                    in_flight: 0,
                    max_queue_depth,
                    high: VecDeque::new(),
                    normal: VecDeque::new(),
                    low: VecDeque::new(),
                }),
            }),
        }
    }

    /// Snapshot currently held permits without taking the queue mutex.
    pub(crate) fn in_flight(&self) -> usize {
        self.inner.in_flight.load(Ordering::Relaxed)
    }

    /// Snapshot immediately available permits without taking the queue mutex.
    pub(crate) fn available(&self) -> usize {
        self.inner
            .max_in_flight
            .saturating_sub(self.inner.in_flight.load(Ordering::Relaxed))
    }

    /// Snapshot live waiters across all priority queues.
    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        let mut state = self.lock();
        state.prune_closed();
        state.total_queued()
    }

    /// Instant non-blocking permit acquisition.
    #[cfg(test)]
    pub(crate) fn try_acquire(&self) -> Option<PriorityPermit> {
        let mut state = self.lock();
        if state.in_flight < state.max_in_flight {
            state.in_flight += 1;
            self.inner
                .in_flight
                .store(state.in_flight, Ordering::Relaxed);
            Some(PriorityPermit {
                inner: Arc::clone(&self.inner),
            })
        } else {
            None
        }
    }

    /// Acquire a permit, waiting up to `timeout` in priority order when saturated.
    pub(crate) async fn acquire(
        &self,
        priority: RoutePriority,
        timeout: Duration,
    ) -> Result<PriorityPermit, QueueAcquireError> {
        let mut rx = {
            let mut state = self.lock();
            if state.in_flight < state.max_in_flight {
                state.in_flight += 1;
                self.inner
                    .in_flight
                    .store(state.in_flight, Ordering::Relaxed);
                return Ok(PriorityPermit {
                    inner: Arc::clone(&self.inner),
                });
            }
            if timeout.is_zero() {
                return Err(QueueAcquireError::Busy);
            }
            state.prune_closed();
            if state.total_queued() >= state.max_queue_depth {
                return Err(QueueAcquireError::Busy);
            }
            let (tx, rx) = oneshot::channel();
            state.queue_mut(priority).push_back(tx);
            rx
        };

        // Ensure any concurrently delivered permit is released if this future
        // is cancelled or times out right after `tx.send(())` succeeded.
        struct WaiterCleanup<'a> {
            inner: &'a Arc<SemaphoreInner>,
            rx: &'a mut oneshot::Receiver<()>,
            acquired: bool,
        }
        impl Drop for WaiterCleanup<'_> {
            fn drop(&mut self) {
                if !self.acquired {
                    self.rx.close();
                    if self.rx.try_recv().is_ok() {
                        release_one(self.inner);
                    }
                }
            }
        }

        let mut guard = WaiterCleanup {
            inner: &self.inner,
            rx: &mut rx,
            acquired: false,
        };
        match tokio::time::timeout(timeout, &mut *guard.rx).await {
            Ok(Ok(())) => {
                guard.acquired = true;
                Ok(PriorityPermit {
                    inner: Arc::clone(&self.inner),
                })
            }
            Ok(Err(_)) | Err(_) => Err(QueueAcquireError::Busy),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Owned permit released automatically when the response stream completes or drops.
pub(crate) struct PriorityPermit {
    inner: Arc<SemaphoreInner>,
}

impl std::fmt::Debug for PriorityPermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("PriorityPermit").finish()
    }
}

impl Drop for PriorityPermit {
    fn drop(&mut self) {
        release_one(&self.inner);
    }
}

fn release_one(inner: &Arc<SemaphoreInner>) {
    let mut state = inner
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    while let Some(waiter) = state.pop_next_waiter() {
        if waiter.send(()).is_ok() {
            // Permit transferred directly to the woken waiter; `in_flight` unchanged.
            return;
        }
    }
    state.in_flight = state.in_flight.saturating_sub(1);
    inner.in_flight.store(state.in_flight, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn zero_timeout_fails_fast_and_preserves_counts() {
        let sem = PrioritySemaphore::new(1, 4);
        let permit = sem.try_acquire().expect("first permit");
        assert_eq!(format!("{permit:?}"), "PriorityPermit");
        assert_eq!(sem.in_flight(), 1);
        assert_eq!(sem.available(), 0);
        assert_eq!(
            sem.acquire(RoutePriority::High, Duration::ZERO).await.err(),
            Some(QueueAcquireError::Busy)
        );
        drop(permit);
        assert_eq!(sem.in_flight(), 0);
        assert_eq!(sem.available(), 1);

        let no_queue = PrioritySemaphore::new(1, 0);
        let held = no_queue.try_acquire().expect("held permit");
        assert_eq!(
            no_queue
                .acquire(RoutePriority::High, Duration::from_millis(50))
                .await
                .err(),
            Some(QueueAcquireError::Busy),
            "zero max_queue_depth must fail fast even with a non-zero timeout"
        );
        drop(held);
    }

    #[tokio::test]
    async fn wakes_high_priority_before_normal_and_low() {
        let sem = PrioritySemaphore::new(1, 8);
        let held = sem.try_acquire().expect("initial permit");

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let spawn_waiter = |priority: RoutePriority, label: &'static str| {
            let sem = sem.clone();
            let order = Arc::clone(&order);
            tokio::spawn(async move {
                let permit = sem
                    .acquire(priority, Duration::from_secs(2))
                    .await
                    .expect("waiter must acquire");
                order.lock().expect("order").push(label);
                drop(permit);
            })
        };

        let low = spawn_waiter(RoutePriority::Low, "low");
        tokio::task::yield_now().await;
        let normal = spawn_waiter(RoutePriority::Normal, "normal");
        tokio::task::yield_now().await;
        let high = spawn_waiter(RoutePriority::High, "high");

        // Wait until all three waiters are queued (bounded so broken queue mutants fail fast).
        for _ in 0..1_000 {
            if sem.queued() >= 3 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(sem.queued(), 3, "all three waiters must enqueue");
        drop(held);

        low.await.expect("low task");
        normal.await.expect("normal task");
        high.await.expect("high task");

        assert_eq!(*order.lock().expect("order"), vec!["high", "normal", "low"]);
        assert_eq!(sem.in_flight(), 0);
    }

    #[tokio::test]
    async fn timed_out_waiter_does_not_leak_permits() {
        let sem = PrioritySemaphore::new(1, 1);
        let held = sem.try_acquire().expect("initial permit");

        let err = sem
            .acquire(RoutePriority::Normal, Duration::from_millis(20))
            .await
            .expect_err("must time out");
        assert_eq!(err, QueueAcquireError::Busy);

        drop(held);
        assert_eq!(sem.in_flight(), 0);
        let next = sem.try_acquire().expect("permit restored cleanly");
        assert_eq!(sem.in_flight(), 1);
        drop(next);
        assert_eq!(sem.in_flight(), 0);
    }

    #[tokio::test]
    async fn closed_waiters_are_pruned_and_woken_waiter_keeps_or_returns_permit() {
        // Pruning: with max_queue_depth = 1, a timed-out waiter leaves a closed sender that
        // must be pruned before admitting the next waiter while `held` is still held.
        let sem = PrioritySemaphore::new(1, 1);
        let held = sem.try_acquire().expect("held");
        assert_eq!(
            sem.acquire(RoutePriority::Normal, Duration::from_millis(10))
                .await
                .err(),
            Some(QueueAcquireError::Busy)
        );
        let mut second = Box::pin(sem.acquire(RoutePriority::Normal, Duration::from_secs(2)));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(
            second.as_mut().poll(&mut cx).is_pending(),
            "pruned slot must enqueue second waiter instead of failing Busy"
        );
        drop(held);
        let permit = second.await.expect("second waiter acquires after release");
        // While this woken waiter holds its permit, in_flight must stay 1 (WaiterCleanup
        // must not double-release when acquired == true).
        assert_eq!(sem.in_flight(), 1);
        drop(permit);
        assert_eq!(sem.in_flight(), 0);

        // Cancelled woken waiter: deliver the permit via `drop(held)` before polling the future
        // again, then drop the future so `WaiterCleanup::drop` must return the delivered permit.
        let held2 = sem.try_acquire().expect("held2");
        let mut fut = Box::pin(sem.acquire(RoutePriority::High, Duration::from_secs(2)));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        assert_eq!(sem.queued(), 1);
        drop(held2);
        assert_eq!(sem.in_flight(), 1, "permit transferred to pending waiter");
        drop(fut);
        assert_eq!(
            sem.in_flight(),
            0,
            "dropping woken unpolled waiter must release the transferred permit"
        );
    }
}
