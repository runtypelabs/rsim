use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

// Keep a process-local fence after completion, disconnection or an out-of-order cancellation.
// A caller must still persist ownership across process restarts.
const RETENTION: Duration = Duration::from_hours(24);
const MAX_BOUND_ATTEMPTS: usize = 16_384;
type AttemptKey = (Arc<str>, Uuid);

pub(super) fn parse_attempt_id(run_id: &str, raw: &str) -> Result<Uuid, &'static str> {
    if run_id.is_empty() || run_id.len() > 128 || run_id.trim() != run_id {
        return Err("bound runId must have 1 to 128 bytes and no surrounding whitespace");
    }
    Uuid::try_parse(raw)
        .ok()
        .filter(|id| id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122 && id.to_string() == raw)
        .ok_or("attemptId must be a canonical lowercase UUIDv4")
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ClaimError {
    Active,
    Retired,
    Full,
}

#[derive(Default)]
pub(super) struct Registry {
    active: HashMap<String, (Option<Uuid>, CancellationToken)>,
    retired: HashSet<AttemptKey>,
    expirations: VecDeque<(Instant, AttemptKey)>,
    // Reserve the retirement slot at admission so even an interrupted run can always be fenced.
    bound_slots: usize,
}

impl Registry {
    fn expire(&mut self, now: Instant) {
        while self.expirations.front().is_some_and(|(expiry, _)| *expiry <= now) {
            let (_, key) = self.expirations.pop_front().expect("front() just returned this entry");
            self.retired.remove(&key);
            self.bound_slots -= 1;
        }
    }

    fn reserve(&mut self, key: &AttemptKey, now: Instant) -> Result<(), ClaimError> {
        self.expire(now);
        if self.retired.contains(key) {
            return Err(ClaimError::Retired);
        }
        if self.bound_slots >= MAX_BOUND_ATTEMPTS {
            return Err(ClaimError::Full);
        }
        self.bound_slots += 1;
        Ok(())
    }

    fn retire(&mut self, key: AttemptKey, now: Instant) {
        self.retired.insert(key.clone());
        self.expirations.push_back((now + RETENTION, key));
    }

    pub(super) fn claim(&mut self, run_id: &str, attempt: Option<Uuid>, token: CancellationToken, now: Instant) -> Result<(), ClaimError> {
        if self.active.contains_key(run_id) {
            return Err(ClaimError::Active);
        }
        if let Some(id) = attempt {
            self.reserve(&(Arc::from(run_id), id), now)?;
        }
        self.active.insert(run_id.to_owned(), (attempt, token));
        Ok(())
    }

    pub(super) fn finish(&mut self, run_id: &str, now: Instant) {
        if let Some((Some(id), _)) = self.active.remove(run_id) {
            self.retire((Arc::from(run_id), id), now);
        }
    }

    pub(super) fn cancel(&mut self, run_id: &str, attempt: Option<Uuid>, now: Instant) -> Result<bool, ClaimError> {
        if let Some((owner, token)) = self.active.get(run_id)
            && *owner == attempt
        {
            token.cancel();
            return Ok(true);
        }
        if let Some(id) = attempt {
            let key = (Arc::from(run_id), id);
            match self.reserve(&key, now) {
                Ok(()) => self.retire(key, now),
                Err(ClaimError::Retired) => {}
                Err(err) => return Err(err),
            }
        }
        Ok(false)
    }

    #[cfg(test)]
    pub(super) fn token(&self, run_id: &str) -> Option<CancellationToken> {
        self.active.get(run_id).map(|(_, token)| token.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_history_does_not_evict_an_attempt_or_lose_an_active_fence() {
        let mut registry = Registry::default();
        let now = Instant::now();
        let active = Some(Uuid::new_v4());
        registry.claim("job", active, CancellationToken::new(), now).unwrap();
        for n in 1..MAX_BOUND_ATTEMPTS {
            assert_eq!(registry.cancel("job", Some(Uuid::from_u128(u128::try_from(n).expect("usize fits in u128"))), now), Ok(false));
        }
        let other = Some(Uuid::new_v4());
        assert_eq!(registry.cancel("later", other, now), Err(ClaimError::Full));
        assert_eq!(registry.claim("later", other, CancellationToken::new(), now), Err(ClaimError::Full));
        assert_eq!(registry.cancel("job", active, now), Ok(true));
        registry.finish("job", now + Duration::from_secs(1));
        assert_eq!(registry.claim("job", active, CancellationToken::new(), now + RETENTION), Err(ClaimError::Retired));
        assert_eq!(registry.bound_slots, 1);
        registry.claim("later", other, CancellationToken::new(), now + RETENTION).unwrap();
        registry.claim("job", active, CancellationToken::new(), now + RETENTION + Duration::from_secs(1)).unwrap();
        assert_eq!(registry.bound_slots, 2);
    }

    #[test]
    fn a_pre_cancel_is_scoped_to_the_pair_and_repeated_cancel_does_not_consume_slots() {
        let mut registry = Registry::default();
        let now = Instant::now();
        let id = Some(Uuid::new_v4());
        assert_eq!(registry.cancel("first", id, now), Ok(false));
        assert_eq!(registry.cancel("first", id, now), Ok(false));
        assert_eq!(registry.bound_slots, 1);
        registry.claim("other", id, CancellationToken::new(), now).unwrap();
        assert_eq!(registry.claim("first", id, CancellationToken::new(), now), Err(ClaimError::Retired));
        assert!(!registry.token("other").unwrap().is_cancelled());
    }
}
