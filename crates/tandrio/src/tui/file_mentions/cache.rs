use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use super::search::OwnedMentionHit;
use super::{DIR_CACHE_TTL, MAX_DIR_CACHE_ENTRIES, MAX_MENTION_CANDIDATES};

const MAX_RANKED_QUERIES_PER_DIR: usize = 8;

/// Cache key scoped to a workspace root and normalized directory prefix.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct DirCacheKey {
    pub workspace_root: PathBuf,
    pub dir_prefix: String,
}

/// Short-lived cached directory scan plus recent pre-ranked queries.
#[derive(Clone, Debug, Default)]
pub(crate) struct CachedDirScan {
    pub deep_files: Option<Arc<Vec<String>>>,
    pub shallow_entries: Option<Arc<Vec<String>>>,
    pub ranked_queries: VecDeque<(String, Vec<OwnedMentionHit>)>,
}

#[derive(Debug)]
struct CacheEntry {
    inserted_at: Instant,
    seq: u64,
    value: CachedDirScan,
}

/// In-memory directory scan cache with 2s TTL and 100-entry FIFO eviction.
#[derive(Debug, Default)]
pub(crate) struct MentionDirCache {
    entries: HashMap<DirCacheKey, CacheEntry>,
    next_seq: u64,
}

impl MentionDirCache {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&self, key: &DirCacheKey, now: Instant) -> Option<&CachedDirScan> {
        self.entries
            .get(key)
            .filter(|entry| Self::is_live(entry, now))
            .map(|entry| &entry.value)
    }

    pub(crate) fn get_ranked(
        &self,
        key: &DirCacheKey,
        needle: &str,
        now: Instant,
    ) -> Option<Vec<OwnedMentionHit>> {
        let scan = self.get(key, now)?;
        scan.ranked_queries
            .iter()
            .rfind(|(cached_needle, _)| cached_needle == needle)
            .map(|(_, hits)| hits.clone())
    }

    pub(crate) fn insert_deep_arc(
        &mut self,
        key: DirCacheKey,
        files: Arc<Vec<String>>,
        now: Instant,
    ) {
        self.prune_expired(now);
        let seq = self.alloc_seq();
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.inserted_at = now;
            entry.seq = seq;
            entry.value.deep_files = Some(files);
            entry.value.ranked_queries.clear();
        } else {
            self.evict_oldest_if_full();
            self.entries.insert(
                key,
                CacheEntry {
                    inserted_at: now,
                    seq,
                    value: CachedDirScan {
                        deep_files: Some(files),
                        shallow_entries: None,
                        ranked_queries: VecDeque::new(),
                    },
                },
            );
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // Test helper wrapping insert_deep_arc.
    pub(crate) fn insert_deep(&mut self, key: DirCacheKey, files: Vec<String>, now: Instant) {
        self.insert_deep_arc(key, Arc::new(files), now);
    }

    pub(crate) fn insert_shallow(&mut self, key: DirCacheKey, entries: Vec<String>, now: Instant) {
        self.prune_expired(now);
        let seq = self.alloc_seq();
        if let Some(entry) = self.entries.get_mut(&key) {
            if entry.value.deep_files.is_none() {
                entry.inserted_at = now;
                entry.seq = seq;
            }
            entry.value.shallow_entries = Some(Arc::new(entries));
            if entry
                .value
                .deep_files
                .as_ref()
                .is_none_or(|deep| deep.is_empty())
            {
                entry.value.ranked_queries.clear();
            }
        } else {
            self.evict_oldest_if_full();
            self.entries.insert(
                key,
                CacheEntry {
                    inserted_at: now,
                    seq,
                    value: CachedDirScan {
                        deep_files: None,
                        shallow_entries: Some(Arc::new(entries)),
                        ranked_queries: VecDeque::new(),
                    },
                },
            );
        }
    }

    pub(crate) fn insert_ranked(
        &mut self,
        key: DirCacheKey,
        needle: String,
        mut hits: Vec<OwnedMentionHit>,
        now: Instant,
    ) {
        let Some(entry) = self
            .entries
            .get_mut(&key)
            .filter(|entry| Self::is_live(entry, now))
        else {
            return;
        };
        hits.truncate(MAX_MENTION_CANDIDATES);
        let queries = &mut entry.value.ranked_queries;
        if let Some(pos) = queries.iter().position(|(q, _)| q == &needle) {
            queries.remove(pos);
        }
        if queries.len() >= MAX_RANKED_QUERIES_PER_DIR {
            queries.pop_front();
        }
        queries.push_back((needle, hits));
    }

    #[cfg_attr(not(test), allow(dead_code))] // Asserted in cache eviction unit tests.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    fn is_live(entry: &CacheEntry, now: Instant) -> bool {
        now.saturating_duration_since(entry.inserted_at) < DIR_CACHE_TTL
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    fn prune_expired(&mut self, now: Instant) {
        self.entries.retain(|_, entry| Self::is_live(entry, now));
    }

    fn evict_oldest_if_full(&mut self) {
        if self.entries.len() < MAX_DIR_CACHE_ENTRIES {
            return;
        }
        if let Some(oldest_key) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.seq)
            .map(|(key, _)| key.clone())
        {
            self.entries.remove(&oldest_key);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::tui::file_mentions::search::OwnedMentionHit;
    use crate::tui::file_mentions::{DIR_CACHE_TTL, MAX_DIR_CACHE_ENTRIES};

    fn make_key(n: usize) -> DirCacheKey {
        DirCacheKey {
            workspace_root: PathBuf::from("/tmp/ws"),
            dir_prefix: format!("dir_{n:03}"),
        }
    }

    #[test]
    fn dir_cache_expires_after_two_seconds_and_evicts_oldest_at_101() {
        let mut cache = MentionDirCache::new();
        let t0 = Instant::now();
        let key0 = make_key(0);
        cache.insert_deep(key0.clone(), vec!["dir_000/a.rs".into()], t0);

        assert!(cache.get(&key0, t0 + Duration::from_millis(1999)).is_some());
        assert!(cache.get(&key0, t0 + DIR_CACHE_TTL).is_none());

        // Fresh cache for 100-entry FIFO eviction check.
        let mut fifo = MentionDirCache::new();
        for i in 0..MAX_DIR_CACHE_ENTRIES {
            fifo.insert_deep(make_key(i), vec![format!("dir_{i:03}/file.rs")], t0);
        }
        assert_eq!(fifo.len(), MAX_DIR_CACHE_ENTRIES);

        // Insert 101st unexpired entry -> entry 0 evicted, 1..=100 retained.
        fifo.insert_deep(
            make_key(MAX_DIR_CACHE_ENTRIES),
            vec!["dir_100/file.rs".into()],
            t0 + Duration::from_millis(500),
        );
        assert_eq!(fifo.len(), MAX_DIR_CACHE_ENTRIES);
        assert!(fifo
            .get(&make_key(0), t0 + Duration::from_millis(500))
            .is_none());
        for i in 1..=MAX_DIR_CACHE_ENTRIES {
            assert!(
                fifo.get(&make_key(i), t0 + Duration::from_millis(500))
                    .is_some(),
                "expected entry {i} to be retained"
            );
        }

        // Expired entries are purged before evicting live entries.
        let mut purge = MentionDirCache::new();
        for i in 0..5 {
            purge.insert_deep(make_key(i), vec![format!("dir_{i:03}/old.rs")], t0);
        }
        let t1 = t0 + Duration::from_millis(1500);
        for i in 5..MAX_DIR_CACHE_ENTRIES {
            purge.insert_deep(make_key(i), vec![format!("dir_{i:03}/live.rs")], t1);
        }
        assert_eq!(purge.len(), MAX_DIR_CACHE_ENTRIES);

        let t2 = t0 + DIR_CACHE_TTL; // 0..5 expired, 5..100 live (500ms old)
        purge.insert_deep(make_key(100), vec!["dir_100/new.rs".into()], t2);
        assert_eq!(purge.len(), 96);
        for i in 0..5 {
            assert!(purge.get(&make_key(i), t2).is_none());
        }
        for i in 5..=100 {
            assert!(
                purge.get(&make_key(i), t2).is_some(),
                "live entry {i} must survive purge"
            );
        }
    }

    #[test]
    fn dir_cache_ranked_queries_bound_and_ttl_semantics() {
        let mut cache = MentionDirCache::new();
        let t0 = Instant::now();
        let key = make_key(0);

        // insert_ranked on missing key does not create entry.
        cache.insert_ranked(
            key.clone(),
            "foo".into(),
            vec![OwnedMentionHit {
                path: "foo.rs".into(),
                score: 10,
                indices: vec![0, 1, 2],
                order: 0,
            }],
            t0,
        );
        assert_eq!(cache.len(), 0);

        cache.insert_shallow(key.clone(), vec!["dir_000/.env".into()], t0);
        cache.insert_deep(key.clone(), vec!["dir_000/a.rs".into()], t0);
        // Preserved shallow entries alongside deep files.
        let scan = cache.get(&key, t0).unwrap();
        assert!(scan.shallow_entries.is_some());
        assert!(scan.deep_files.is_some());

        // Cap ranked queries to 8 and hits per query to 25.
        let many_hits: Vec<OwnedMentionHit> = (0..30)
            .map(|i| OwnedMentionHit {
                path: format!("f{i}.rs"),
                score: 50 - i as i32,
                indices: vec![0],
                order: i,
            })
            .collect();
        for q in 0..9 {
            cache.insert_ranked(
                key.clone(),
                format!("q{q}"),
                many_hits.clone(),
                t0 + Duration::from_millis(100),
            );
        }
        assert!(cache
            .get_ranked(&key, "q0", t0 + Duration::from_millis(100))
            .is_none());
        let q8 = cache
            .get_ranked(&key, "q8", t0 + Duration::from_millis(100))
            .expect("latest ranked query kept");
        assert_eq!(q8.len(), 25);

        // Updating deep_files clears stale ranked_queries while keeping shallow_entries.
        cache.insert_deep(
            key.clone(),
            vec!["dir_000/b.rs".into()],
            t0 + Duration::from_millis(200),
        );
        assert!(cache
            .get_ranked(&key, "q8", t0 + Duration::from_millis(200))
            .is_none());
        assert!(cache
            .get(&key, t0 + Duration::from_millis(200))
            .unwrap()
            .shallow_entries
            .is_some());

        // insert_ranked does NOT extend TTL past t0 + 200ms + 2000ms.
        cache.insert_ranked(
            key.clone(),
            "fresh".into(),
            vec![],
            t0 + Duration::from_millis(1500),
        );
        assert!(cache
            .get_ranked(&key, "fresh", t0 + Duration::from_millis(2200))
            .is_none());

        // insert_shallow after insert_deep does NOT extend deep_files past its 2s TTL.
        let deep_t0 = t0 + Duration::from_secs(10);
        let shallow_key = make_key(1);
        cache.insert_deep(shallow_key.clone(), vec!["dir_001/deep.rs".into()], deep_t0);
        cache.insert_shallow(
            shallow_key.clone(),
            vec!["dir_001/.env".into()],
            deep_t0 + Duration::from_millis(1800),
        );
        assert!(cache
            .get(&shallow_key, deep_t0 + Duration::from_millis(1999))
            .is_some());
        assert!(cache.get(&shallow_key, deep_t0 + DIR_CACHE_TTL).is_none());
    }
}
