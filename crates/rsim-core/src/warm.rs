use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

#[derive(Debug, Clone)]
pub struct PrefixReady {
    variant_idx: usize,
    sent: Arc<AtomicBool>,
    tx: UnboundedSender<usize>,
}

impl PrefixReady {
    pub(crate) fn waiting(&self) -> bool {
        !self.sent.load(Ordering::Acquire)
    }

    pub(crate) fn signal(&self) {
        if !self.sent.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(self.variant_idx);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prefix {
    Cold,
    Warming,
    Warm,
}

pub(crate) struct WarmGate {
    prefixes: Vec<Prefix>,
    tx: UnboundedSender<usize>,
    rx: UnboundedReceiver<usize>,
}

impl WarmGate {
    pub(crate) fn new(variants: usize, enabled: bool) -> Self {
        let (tx, rx) = unbounded_channel();
        Self { prefixes: vec![if enabled { Prefix::Cold } else { Prefix::Warm }; variants], tx, rx }
    }

    pub(crate) fn next<T>(&self, pending: &mut VecDeque<T>, variant_idx: impl Fn(&T) -> usize) -> Option<T> {
        let at = pending.iter().position(|item| self.prefixes[variant_idx(item)] != Prefix::Warming)?;
        pending.remove(at)
    }

    pub(crate) fn lead(&mut self, variant_idx: usize) -> Option<PrefixReady> {
        if self.prefixes[variant_idx] != Prefix::Cold {
            return None;
        }
        self.prefixes[variant_idx] = Prefix::Warming;
        Some(PrefixReady { variant_idx, sent: Arc::default(), tx: self.tx.clone() })
    }

    pub(crate) fn drain(&mut self) {
        while let Ok(variant_idx) = self.rx.try_recv() {
            self.prefixes[variant_idx] = Prefix::Warm;
        }
    }

    pub(crate) async fn released(&mut self) {
        if let Some(variant_idx) = self.rx.recv().await {
            self.prefixes[variant_idx] = Prefix::Warm;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_warming_variant_waits_and_its_first_signal_releases_it() {
        let mut gate = WarmGate::new(2, true);
        let mut pending = VecDeque::from([0, 1, 0, 1]);
        assert_eq!(gate.next(&mut pending, |v| *v), Some(0));
        let first = gate.lead(0).unwrap();
        assert_eq!(gate.next(&mut pending, |v| *v), Some(1), "variant 1 does not wait for variant 0");
        let second = gate.lead(1).unwrap();
        assert_eq!(gate.next(&mut pending, |v| *v), None);

        second.signal();
        second.signal();
        assert!(!second.waiting() && first.waiting());
        gate.drain();
        assert_eq!(gate.next(&mut pending, |v| *v), Some(1));
        assert!(gate.lead(1).is_none(), "a warm variant has no second leader");
        assert_eq!(gate.next(&mut pending, |v| *v), None);
        first.signal();
        gate.drain();
        assert_eq!(gate.next(&mut pending, |v| *v), Some(0));
    }

    #[test]
    fn a_disabled_gate_keeps_plan_order_and_has_no_leader() {
        let mut gate = WarmGate::new(2, false);
        let mut pending = VecDeque::from([1, 0, 1]);
        assert!(gate.lead(1).is_none());
        assert_eq!(std::iter::from_fn(|| gate.next(&mut pending, |v| *v)).collect::<Vec<_>>(), [1, 0, 1]);
    }
}
