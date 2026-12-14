use crate::sync::LockExt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

pub(crate) fn millions(units: u64) -> f64 {
    units as f64 / 1_000_000.0
}

pub(crate) fn usd_from_micros(micros: u64) -> f64 {
    millions(micros)
}

pub const DEFAULT_CALL_RESERVATION_MICROUSD: u64 = 10_000;

pub(crate) type Limit<'a> = (&'a AtomicU64, u64);

/// One operation; neither balance is released until the same receipt settles both.
pub(crate) struct ModelHolds<'a> {
    run: BudgetReservation<'a>,
    episode: Option<BudgetReservation<'a>>,
}

impl ModelHolds<'_> {
    pub(crate) fn episode_limit(&self) -> Option<u64> {
        self.episode.as_ref().map(BudgetReservation::amount)
    }

    pub(crate) fn settle(self, amount: u64) {
        self.run.settle(amount);
        if let Some(episode) = self.episode {
            episode.settle(amount);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CallBudget {
    Model { bound: bool },
    Fixed(u64),
    UpTo(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Denied {
    Run,
    Episode,
    Cancelled,
}

/// One waiter set per run, with independent in-flight totals for the run
/// and each episode. Every entry is pinned by a live reservation's borrow
/// of that counter and is removed when its last reservation ends.
#[derive(Default)]
struct Active {
    holds: HashMap<usize, u64>,
    unresolved: bool,
    closed: bool,
}

impl Active {
    fn key(counter: &AtomicU64) -> usize {
        std::ptr::from_ref(counter).addr()
    }

    fn held(&self, counter: &AtomicU64) -> u64 {
        self.holds.get(&Self::key(counter)).copied().unwrap_or(0)
    }

    fn track(&mut self, hold: &mut BudgetReservation<'_>, owner: &RunBudgetSignal) {
        *self.holds.entry(Self::key(hold.counter)).or_default() += hold.reserved;
        hold.owner = Some(owner.clone());
    }

    fn release(&mut self, hold: &BudgetReservation<'_>) {
        let key = Self::key(hold.counter);
        let remaining = self.holds.get_mut(&key).expect("active budget hold");
        *remaining -= hold.reserved;
        if *remaining == 0 {
            self.holds.remove(&key);
        }
    }
}

#[derive(Default)]
struct State {
    exhausted: AtomicBool,
    active: Mutex<Active>,
    changed: Notify,
    cancel: CancellationToken,
}

#[derive(Clone, Default)]
pub(crate) struct RunBudgetSignal(Arc<State>);

impl RunBudgetSignal {
    pub(crate) fn new(cancel: CancellationToken) -> Self {
        Self(Arc::new(State { cancel, ..Default::default() }))
    }

    pub(crate) fn exhaust(&self) {
        self.0.exhausted.store(true, Ordering::SeqCst);
        self.0.changed.notify_waiters();
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.0.exhausted.load(Ordering::SeqCst)
    }

    /// An unresolved operation still occupies capacity, but cannot unblock a waiter.
    pub(crate) fn committed(&self, counter: &AtomicU64) -> u64 {
        let active = self.0.active.locked();
        counter.load(Ordering::SeqCst).saturating_sub(active.held(counter))
    }

    /// Stop new reservations before reconciling. A dropped hold is not proof of a charge,
    /// even if its reserved amount happens to match the sum of the episode receipts.
    pub(crate) fn close(&self, counter: &AtomicU64) -> Option<u64> {
        let mut active = self.0.active.locked();
        active.closed = true;
        self.0.changed.notify_waiters();
        (active.holds.is_empty() && !active.unresolved).then(|| counter.load(Ordering::SeqCst))
    }

    /// Arm the waiter before inspecting counters so even an immediate
    /// settlement cannot be missed. Never await while holding either budget.
    async fn with_capacity<T>(
        &self,
        run: Limit<'_>,
        episode: Option<Limit<'_>>,
        bounds: std::ops::RangeInclusive<u64>,
        mut take: impl FnMut(&mut Active, u64) -> Option<T>,
    ) -> Result<T, Denied> {
        loop {
            let changed = self.0.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            {
                let mut active = self.0.active.locked();
                if active.closed || self.0.cancel.is_cancelled() {
                    return Err(Denied::Cancelled);
                }
                if self.exhausted() {
                    return Err(Denied::Run);
                }
                // INVARIANT: A temporary hold may delay a grant, but only committed spend shrinks it.
                let mut grant = *bounds.end();
                let mut available = u64::MAX;
                for (limit, reason) in [(Some(run), Denied::Run), (episode, Denied::Episode)] {
                    let Some((counter, cap)) = limit else { continue };
                    let used = counter.load(Ordering::SeqCst);
                    grant = grant.min(cap.saturating_sub(used.saturating_sub(active.held(counter))));
                    if grant < *bounds.start() {
                        return Err(reason);
                    }
                    available = available.min(cap.saturating_sub(used));
                }
                if available >= grant {
                    if let Some(value) = take(&mut active, grant) {
                        return Ok(value);
                    }
                    // A reported charge raced the checked reservation.
                    continue;
                }
            }
            tokio::select! {
                () = self.0.cancel.cancelled() => return Err(Denied::Cancelled),
                () = changed => {}
            }
        }
    }

    pub(crate) async fn available(&self, run: Limit<'_>) -> Result<(), Denied> {
        self.with_capacity(run, None, 1..=1, |_, _| Some(())).await
    }

    pub(crate) async fn acquire<'a>(&self, run: Limit<'a>) -> Result<BudgetReservation<'a>, Denied> {
        self.with_capacity(run, None, 1..=1, |active, _| {
            let mut hold = BudgetReservation::acquire(run.0, run.1)?;
            active.track(&mut hold, self);
            Some(hold)
        })
        .await
    }

    pub(crate) async fn acquire_if<'a>(&self, run: Option<Limit<'a>>) -> Result<Option<BudgetReservation<'a>>, Denied> {
        match run {
            None => Ok(None),
            Some(limit) => self.acquire(limit).await.map(Some),
        }
    }

    pub(crate) async fn acquire_model<'a>(
        &self,
        run: Option<Limit<'a>>,
        episode: Option<Limit<'a>>,
    ) -> Result<Option<ModelHolds<'a>>, Denied> {
        let Some(episode) = episode else {
            return Ok(self.acquire_if(run).await?.map(|run| ModelHolds { run, episode: None }));
        };
        let (run, episode) = self.acquire_pair(run.ok_or(Denied::Run)?, episode, CallBudget::Model { bound: true }).await?;
        Ok(Some(ModelHolds { run, episode: Some(episode) }))
    }

    pub(crate) async fn acquire_pair<'a>(
        &self,
        run: Limit<'a>,
        episode: Limit<'a>,
        policy: CallBudget,
    ) -> Result<(BudgetReservation<'a>, BudgetReservation<'a>), Denied> {
        if std::ptr::eq(run.0, episode.0) {
            return Err(Denied::Episode);
        }
        let bounds = match policy {
            CallBudget::Fixed(0) | CallBudget::UpTo(0) => return Err(Denied::Run),
            CallBudget::Fixed(amount) => amount..=amount,
            CallBudget::UpTo(amount) => 1..=amount,
            CallBudget::Model { .. } => 1..=1,
        };
        let reserve = |(counter, cap): Limit<'a>, is_episode, grant| match policy {
            CallBudget::Fixed(_) | CallBudget::UpTo(_) => BudgetReservation::reserve(counter, cap, grant),
            CallBudget::Model { bound } if is_episode => BudgetReservation::for_episode(counter, cap, bound),
            CallBudget::Model { .. } => BudgetReservation::acquire(counter, cap),
        };
        self.with_capacity(run, Some(episode), bounds, |active, grant| {
            let mut run_hold = reserve(run, false, grant)?;
            let Some(mut episode_hold) = reserve(episode, true, grant) else {
                run_hold.settle(0);
                return None;
            };
            active.track(&mut run_hold, self);
            active.track(&mut episode_hold, self);
            Some((run_hold, episode_hold))
        })
        .await
    }
}

fn update(counter: &AtomicU64, next: impl Fn(u64) -> Option<u64>) -> Option<u64> {
    let mut used = counter.load(Ordering::SeqCst);
    loop {
        match counter.compare_exchange_weak(used, next(used)?, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(previous) => return Some(previous),
            Err(observed) => used = observed,
        }
    }
}

/// Reserve the entire requested amount or nothing, even under concurrent updates.
pub fn try_reserve_budget(counter: &AtomicU64, cap: u64, reserve: u64) -> bool {
    reserve != 0 && update(counter, |used| used.checked_add(reserve).filter(|&next| next <= cap)).is_some()
}

pub fn settle_budget(counter: &AtomicU64, reserved: u64, actual: u64) {
    update(counter, |used| Some(used.saturating_sub(reserved).saturating_add(actual)));
}

pub(crate) fn add_spend(counter: &AtomicU64, amount: u64) -> u64 {
    update(counter, |used| Some(used.saturating_add(amount))).expect("the closure always returns Some").saturating_add(amount)
}

/// A hold is not a charge. Dropping an unresolved hold must not make its capacity
/// available to another caller: the provider may already have accepted the request.
#[must_use]
pub struct BudgetReservation<'a> {
    counter: &'a AtomicU64,
    reserved: u64,
    owner: Option<RunBudgetSignal>,
}

debug_fields!(BudgetReservation<'_>, reserved);

impl<'a> BudgetReservation<'a> {
    pub fn reserve(counter: &'a AtomicU64, cap: u64, upper_bound: u64) -> Option<Self> {
        try_reserve_budget(counter, cap, upper_bound).then_some(Self { counter, reserved: upper_bound, owner: None })
    }

    /// The default hold estimates in-flight usage where no explicit upper bound
    /// was supplied. Never include more than the actual remaining balance.
    pub(crate) fn acquire(counter: &'a AtomicU64, cap: u64) -> Option<Self> {
        let before = update(counter, |used| (used < cap).then(|| used.saturating_add(DEFAULT_CALL_RESERVATION_MICROUSD).min(cap)))?;
        Some(Self { counter, reserved: DEFAULT_CALL_RESERVATION_MICROUSD.min(cap - before), owner: None })
    }

    /// The host reserves against catalog prices. Give a serialized episode operation
    /// its full remaining ceiling rather than a local estimate of the next charge.
    pub(crate) fn for_episode(counter: &'a AtomicU64, cap: u64, hosted: bool) -> Option<Self> {
        if !hosted {
            return Self::acquire(counter, cap);
        }
        let before = update(counter, |used| (used < cap).then_some(cap))?;
        Some(Self { counter, reserved: cap - before, owner: None })
    }

    pub(crate) fn amount(&self) -> u64 {
        self.reserved
    }

    /// Settle once with observed cost, or zero for an operation known not to have run.
    pub fn settle(mut self, actual: u64) {
        self.finish(Some(actual));
    }

    fn finish(&mut self, actual: Option<u64>) {
        let owner = self.owner.take();
        let mut active = owner.as_ref().map(|o| o.0.active.locked());
        if let Some(actual) = actual {
            settle_budget(self.counter, self.reserved, actual);
        }
        if let Some(active) = active.as_mut() {
            active.unresolved |= actual.is_none();
            active.release(self);
        }
        drop(active);
        if let Some(owner) = owner {
            owner.0.changed.notify_waiters();
        }
    }
}

impl Drop for BudgetReservation<'_> {
    fn drop(&mut self) {
        if self.owner.is_some() {
            self.finish(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn paired_grant_waits_for_holds_and_recomputes_after_settlement() {
        let gate = RunBudgetSignal::default();
        let run = AtomicU64::new(0);
        let episode = AtomicU64::new(10);
        let other = AtomicU64::new(0);
        let (a, b) = gate.acquire_pair((&run, 100), (&other, 100), CallBudget::UpTo(85)).await.unwrap();
        let next = gate.acquire_pair((&run, 100), (&episode, 80), CallBudget::UpTo(90));
        tokio::pin!(next);
        assert!(futures::poll!(&mut next).is_pending());
        assert_eq!(episode.load(Ordering::SeqCst), 10);
        b.settle(40);
        a.settle(40);
        let (run_hold, episode_hold) = tokio::time::timeout(std::time::Duration::from_secs(1), next).await.unwrap().unwrap();
        assert_eq!((run_hold.amount(), episode_hold.amount()), (60, 60));
        episode_hold.settle(25);
        run_hold.settle(25);
        assert_eq!(gate.close(&run), Some(65));
        assert_eq!(episode.load(Ordering::SeqCst), 35);
    }

    #[tokio::test]
    async fn uncertain_drop_cancellation_and_normal_settlement_wake_full_budget_waiters() {
        use std::time::Duration;
        for action in ["settle", "drop", "cancel"] {
            let cancel = CancellationToken::new();
            let gate = RunBudgetSignal::new(cancel.clone());
            let spent = AtomicU64::new(0);
            let inflight = gate.acquire((&spent, 100)).await.unwrap();
            let waiting = gate.available((&spent, 100));
            tokio::pin!(waiting);
            assert!(futures::poll!(&mut waiting).is_pending());
            let expected = match action {
                "settle" => {
                    inflight.settle(20);
                    Ok(())
                }
                "drop" => {
                    drop(inflight);
                    Err(Denied::Run)
                }
                _ => {
                    cancel.cancel();
                    Err(Denied::Cancelled)
                }
            };
            assert_eq!(tokio::time::timeout(Duration::from_secs(1), waiting).await.unwrap(), expected);
            assert_eq!(spent.load(Ordering::SeqCst), if action == "settle" { 20 } else { 100 });
            assert!(!gate.exhausted());
            assert_eq!(gate.close(&spent), (action == "settle").then_some(20));
            assert!(matches!(gate.acquire((&spent, 200)).await, Err(Denied::Cancelled)));
        }
    }

    #[test]
    fn only_confirmed_work_releases_held_capacity() {
        let counter = AtomicU64::new(0);
        {
            let _unresolved = BudgetReservation::reserve(&counter, 100, 70).unwrap();
        }
        assert!(BudgetReservation::reserve(&counter, 100, 31).is_none());
        BudgetReservation::reserve(&counter, 100, 30).unwrap().settle(0);
        assert_eq!(counter.load(Ordering::SeqCst), 70);
        BudgetReservation::reserve(&counter, 100, 30).unwrap().settle(24);
        assert_eq!(counter.load(Ordering::SeqCst), 94);
    }
}
