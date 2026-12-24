use crate::sync::LockExt;
use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::Notify;

pub(crate) const TOOL_ORDER_HEADER: &str = "x-rsim-tool-order";

const MISSING_CALL_LIMIT: Duration = Duration::from_secs(1);

static NEXT_BATCH: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Place {
    batch: u64,
    index: usize,
}

impl Place {
    pub(crate) fn batch(ordered: bool) -> impl Iterator<Item = Self> {
        let batch = NEXT_BATCH.fetch_add(1, Ordering::Relaxed);
        (0..if ordered { usize::MAX } else { 0 }).map(move |index| Self { batch, index })
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.batch, self.index)
    }
}

impl FromStr for Place {
    type Err = ();

    fn from_str(text: &str) -> Result<Self, ()> {
        let (batch, index) = text.split_once('/').ok_or(())?;
        Ok(Self { batch: batch.parse().map_err(drop)?, index: index.parse().map_err(drop)? })
    }
}

#[derive(Default)]
struct Batch {
    id: u64,
    next: usize,
    arrived: HashSet<usize>,
    finished: HashSet<usize>,
}

#[derive(Default)]
pub(crate) struct ToolOrder {
    batch: Mutex<Batch>,
    changed: Notify,
}

pub(crate) struct ToolTurn<'a> {
    order: &'a ToolOrder,
    place: Place,
}

impl ToolOrder {
    pub(crate) async fn wait(&self, place: Place) -> ToolTurn<'_> {
        // INVARIANT: the turn exists before the first await, so a dropped request still lets later calls go on.
        let turn = ToolTurn { order: self, place };
        {
            let mut batch = self.batch.locked();
            if batch.id != place.batch {
                *batch = Batch { id: place.batch, ..Batch::default() };
            }
            batch.arrived.insert(place.index);
        }
        self.changed.notify_waiters();
        loop {
            let changed = self.changed.notified();
            let next_arrived = {
                let batch = self.batch.locked();
                if batch.id != place.batch || place.index <= batch.next {
                    return turn;
                }
                batch.arrived.contains(&batch.next)
            };
            if next_arrived {
                changed.await;
            } else if tokio::time::timeout(MISSING_CALL_LIMIT, changed).await.is_err() {
                self.finish(place.batch, None);
            }
        }
    }

    fn finish(&self, id: u64, index: Option<usize>) {
        let mut batch = self.batch.locked();
        if batch.id == id {
            match index {
                Some(index) => drop(batch.finished.insert(index)),
                None if !batch.arrived.contains(&batch.next) => batch.next += 1,
                None => {}
            }
            while batch.finished.contains(&batch.next) {
                batch.next += 1;
            }
        }
        drop(batch);
        self.changed.notify_waiters();
    }
}

impl Drop for ToolTurn<'_> {
    fn drop(&mut self) {
        self.order.finish(self.place.batch, Some(self.place.index));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    async fn run(arrivals: &[usize]) -> Vec<usize> {
        let order = Arc::new(ToolOrder::default());
        let log = Arc::new(Mutex::new(Vec::new()));
        let places: Vec<Place> = Place::batch(true).take(8).collect();
        let calls: Vec<_> = arrivals
            .iter()
            .map(|&index| {
                let (order, log, place) = (Arc::clone(&order), Arc::clone(&log), places[index]);
                tokio::spawn(async move {
                    let turn = order.wait(place).await;
                    tokio::time::sleep(Duration::from_millis(8 - index as u64)).await;
                    log.locked().push(index);
                    drop(turn);
                })
            })
            .collect();
        for call in calls {
            call.await.unwrap();
        }
        log.locked().clone()
    }

    #[tokio::test]
    async fn calls_run_in_the_listed_order_whatever_order_they_arrive_in() {
        assert_eq!(run(&[2, 0, 3, 1]).await, [0, 1, 2, 3]);
        assert_eq!(run(&[3, 2, 1, 0]).await, [0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn a_call_that_never_arrives_does_not_hold_the_others_for_long() {
        let started = std::time::Instant::now();
        assert_eq!(run(&[3, 1]).await, [1, 3]);
        assert!(started.elapsed() < MISSING_CALL_LIMIT * 4);
    }

    #[tokio::test]
    async fn a_dropped_call_lets_the_next_one_run() {
        let order = ToolOrder::default();
        let places: Vec<Place> = Place::batch(true).take(2).collect();
        drop(order.wait(places[0]).await);
        tokio::time::timeout(Duration::from_millis(500), order.wait(places[1])).await.unwrap();
    }

    #[test]
    fn a_place_survives_the_header() {
        let place = Place::batch(true).nth(3).unwrap();
        assert_eq!(place.to_string().parse(), Ok(place));
        assert!("7".parse::<Place>().is_err());
        assert_eq!(Place::batch(false).next(), None);
    }
}
