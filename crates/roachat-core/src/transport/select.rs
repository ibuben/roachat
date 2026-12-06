//! Which public services carry a given drop (rendezvous / HRW hashing).
//!
//! Every drop gets its own ranking of the services of one kind:
//! `score = SHA256("roachat/hrw/v1" ‖ drop ‖ service name)`, highest first. Sender and
//! recipient compute the same ranking from the drop id alone, so they meet without
//! talking to each other; load spreads evenly over the pool; blocking a few services
//! moves only the drops ranked on them.
//!
//! The recipient watches the top `watch` services. The sender publishes to the first
//! `publish` of those that are up (falling back to the top ones if too few are), so a
//! down or blocked service is skipped and the envelope still lands where it is watched.
//! P2P is not selected here: it always gets everything.

use sha2::{Digest, Sha256};

/// (publish, watch) per transport kind; `None` = not selected, use every instance.
pub fn fanout(kind: &str) -> Option<(usize, usize)> {
    match kind {
        "nostr" => Some((3, 5)),
        "mqtt" => Some((2, 3)),
        _ => None,
    }
}

fn score(drop: &str, name: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"roachat/hrw/v1");
    h.update((drop.len() as u64).to_be_bytes());
    h.update(drop.as_bytes());
    h.update(name.as_bytes());
    h.finalize().into()
}

/// Indices into `names`, best first, for `drop`.
pub fn rank(drop: &str, names: &[&str]) -> Vec<usize> {
    let mut v: Vec<(usize, [u8; 32])> = names.iter().enumerate().map(|(i, n)| (i, score(drop, n))).collect();
    v.sort_by(|a, b| b.1.cmp(&a.1));
    v.into_iter().map(|(i, _)| i).collect()
}

/// Services (indices into `names`) the recipient of `drop` watches.
pub fn watchers(drop: &str, names: &[&str], watch: usize) -> Vec<usize> {
    let mut r = rank(drop, names);
    r.truncate(watch);
    r
}

/// Services to publish `drop` to: the first `publish` watched ones that are up;
/// if fewer are up, topped up with the best-ranked watched ones anyway.
pub fn publishers(drop: &str, names: &[&str], up: &[bool], publish: usize, watch: usize) -> Vec<usize> {
    let w = watchers(drop, names, watch);
    let mut out: Vec<usize> = w.iter().copied().filter(|&i| up[i]).take(publish).collect();
    for &i in &w {
        if out.len() >= publish {
            break;
        }
        if !out.contains(&i) {
            out.push(i);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("nostr:relay{i}.example")).collect()
    }

    #[test]
    fn same_answer_for_everyone_and_independent_of_order() {
        let p = pool(16);
        let names: Vec<&str> = p.iter().map(String::as_str).collect();
        let mut rev = names.clone();
        rev.reverse();
        let a: Vec<&str> = watchers("abc", &names, 5).iter().map(|&i| names[i]).collect();
        let mut b: Vec<&str> = watchers("abc", &rev, 5).iter().map(|&i| rev[i]).collect();
        let mut a2 = a.clone();
        a2.sort();
        b.sort();
        assert_eq!(a2, b);
        assert_eq!(a.len(), 5);
    }

    #[test]
    fn published_where_watched_even_with_failures() {
        let p = pool(16);
        let names: Vec<&str> = p.iter().map(String::as_str).collect();
        for d in 0..500 {
            let drop = format!("{d:040x}");
            let w = watchers(&drop, &names, 5);
            // Two of the watched ones are down: publishing skips them, stays watched.
            let mut up = vec![true; 16];
            up[w[0]] = false;
            up[w[2]] = false;
            let p = publishers(&drop, &names, &up, 3, 5);
            assert_eq!(p.len(), 3);
            assert!(p.iter().all(|i| w.contains(i) && up[*i]));
            // Everything down: still publishes to the top ones (they may come back).
            let p = publishers(&drop, &names, &vec![false; 16], 3, 5);
            assert_eq!(p, w[..3]);
        }
    }

    #[test]
    fn load_spreads_and_list_changes_move_little() {
        let p = pool(16);
        let names: Vec<&str> = p.iter().map(String::as_str).collect();
        let mut count = vec![0usize; 16];
        let drops: Vec<String> = (0..4000).map(|d| format!("{d:040x}")).collect();
        for d in &drops {
            for i in watchers(d, &names, 5) {
                count[i] += 1;
            }
        }
        // Expected 4000·5/16 = 1250 each.
        assert!(count.iter().all(|&c| (1050..1450).contains(&c)), "{count:?}");

        // Removing one relay changes the watch set only for drops that used it.
        let fewer: Vec<&str> = names[1..].to_vec();
        let changed = drops
            .iter()
            .filter(|d| {
                let before: Vec<&str> = watchers(d, &names, 5).iter().map(|&i| names[i]).filter(|n| *n != names[0]).collect();
                let after: Vec<&str> = watchers(d, &fewer, 5).iter().map(|&i| fewer[i]).collect();
                !after.starts_with(&before)
            })
            .count();
        assert_eq!(changed, 0);
    }
}
