//! A bounded TTL cache with single-flight loading: one caller fetches a miss,
//! and concurrent callers for the same key wait on the same result.
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
type Slot<T> = Arc<OnceLock<Result<T, String>>>;
struct Entry<T> {
    value: Slot<T>,
    time: Instant,
    last: Instant,
    size: usize,
}
pub struct Cache<T> {
    map: Mutex<HashMap<String, Entry<T>>>,
    cap: usize,
    ttl: Duration,
    budget: usize,
}
impl<T: Clone> Cache<T> {
    pub fn new(cap: usize, seconds: u64, budget: usize) -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            cap,
            ttl: Duration::from_secs(seconds),
            budget,
        }
    }
    pub fn get(
        &self,
        key: String,
        refresh: bool,
        load: impl FnOnce() -> Result<T, String>,
        cost: impl FnOnce(&T) -> usize,
    ) -> Result<T, String> {
        self.get_if(key, refresh, |_| true, load, cost)
    }

    // A result loaded from another process may have a shorter remaining TTL.
    pub fn get_if(
        &self,
        key: String,
        refresh: bool,
        valid: impl FnOnce(&T) -> bool,
        load: impl FnOnce() -> Result<T, String>,
        cost: impl FnOnce(&T) -> usize,
    ) -> Result<T, String> {
        let (cell, leader) = {
            let mut map = self.map.lock().unwrap();
            if map.get(&key).is_some_and(|e| {
                e.value.get().is_some_and(|v| {
                    refresh || e.time.elapsed() >= self.ttl || !v.as_ref().is_ok_and(valid)
                })
            }) {
                map.remove(&key);
            }
            let leader = !map.contains_key(&key);
            let item = map.entry(key.clone()).or_insert_with(|| Entry {
                value: Arc::new(OnceLock::new()),
                time: Instant::now(),
                last: Instant::now(),
                size: 0,
            });
            item.last = Instant::now();
            (item.value.clone(), leader)
        };
        let result = cell.get_or_init(load);
        if leader {
            let mut map = self.map.lock().unwrap();
            if map.get(&key).is_some_and(|e| Arc::ptr_eq(&cell, &e.value)) {
                if let Ok(value) = result {
                    map.get_mut(&key).unwrap().size = cost(value);
                    while map.len() > self.cap
                        || map.values().map(|e| e.size).sum::<usize>() > self.budget
                    {
                        let Some(k) = map
                            .iter()
                            .filter(|(_, e)| e.value.get().is_some())
                            .min_by_key(|(_, e)| e.last)
                            .map(|(k, _)| k.clone())
                        else {
                            break;
                        };
                        map.remove(&k);
                    }
                } else {
                    map.remove(&key);
                }
            }
        }
        result.clone()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cache_limits() {
        let c = Cache::new(2, 30, 5);
        assert_eq!(c.get("a".into(), false, || Ok(2), |v| *v), Ok(2));
        assert_eq!(c.get("a".into(), false, || Ok(3), |v| *v), Ok(2));
        assert_eq!(c.get("a".into(), true, || Ok(3), |v| *v), Ok(3));
        c.get("b".into(), false, || Ok(4), |v| *v).unwrap();
        assert_eq!(c.map.lock().unwrap().len(), 1);
        assert!(c
            .get("x".into(), false, || Err("bad".into()), |v| *v)
            .is_err());
        assert_eq!(c.get("x".into(), false, || Ok(1), |v| *v), Ok(1));
    }
    #[test]
    fn concurrent() {
        use std::sync::atomic::{AtomicUsize, Ordering::*};
        let count = AtomicUsize::new(0);
        let cache = Cache::new(5, 60, 10);
        std::thread::scope(|s| {
            for _ in 0..6 {
                s.spawn(|| {
                    assert_eq!(
                        cache.get(
                            "x".into(),
                            false,
                            || {
                                count.fetch_add(1, SeqCst);
                                std::thread::sleep(Duration::from_millis(10));
                                Ok(1)
                            },
                            |v| *v
                        ),
                        Ok(1)
                    );
                });
            }
        });
        assert_eq!(count.load(SeqCst), 1);
    }
}
