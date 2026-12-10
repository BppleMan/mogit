use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Maps `f` over `items` using at most `concurrency.max(1).min(items.len())` scoped worker threads,
/// preserving exact deterministic input order in the returned `Vec<R>`.
pub fn parallel_map<T, R, F>(items: &[T], concurrency: usize, f: F) -> Vec<R>
where
    T: Sync,
    R: Send,
    F: Fn(&T) -> R + Sync,
{
    if items.is_empty() {
        return Vec::new();
    }

    let workers = concurrency.max(1).min(items.len());
    if workers == 1 {
        return items.iter().map(&f).collect();
    }

    let next_idx = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<R>>> = (0..items.len()).map(|_| Mutex::new(None)).collect();

    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                    if idx >= items.len() {
                        break;
                    }
                    let result = f(&items[idx]);
                    if let Ok(mut guard) = slots[idx].lock() {
                        *guard = Some(result);
                    }
                }
            });
        }
    });

    let mut ordered = Vec::with_capacity(items.len());
    for slot in slots {
        if let Ok(mut guard) = slot.into_inner()
            && let Some(val) = guard.take()
        {
            ordered.push(val);
        }
    }
    ordered
}

#[cfg(test)]
mod tests {
    use super::parallel_map;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn parallel_map_preserves_order_and_respects_concurrency_bound() {
        let items: Vec<usize> = (0..12).collect();
        let active = AtomicUsize::new(0);
        let max_seen = AtomicUsize::new(0);

        let out = parallel_map(&items, 3, |&x| {
            let cur = active.fetch_add(1, Ordering::SeqCst) + 1;
            max_seen.fetch_max(cur, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            active.fetch_sub(1, Ordering::SeqCst);
            x * 10
        });

        assert_eq!(out, items.iter().map(|x| x * 10).collect::<Vec<_>>());
        assert!(max_seen.load(Ordering::SeqCst) <= 3);
    }

    #[test]
    fn parallel_map_handles_empty_and_zero_concurrency() {
        let empty: Vec<i32> = parallel_map::<i32, i32, _>(&[], 4, |x| *x);
        assert!(empty.is_empty());

        let out = parallel_map(&[1, 2, 3], 0, |x| x + 1);
        assert_eq!(out, vec![2, 3, 4]);
    }
}
