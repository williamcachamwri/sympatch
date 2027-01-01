use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::hash;
use crate::lang::{Language, Outline, index_source};

/// Hard caps for bounded content-addressed outline caching (prevents unbounded RAM growth).
pub const MAX_CACHE_ENTRIES: usize = 128;
pub const MAX_CACHE_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    file_hash: String,
    language: Language,
    path_label: String,
}

struct CachedItem {
    outline: Arc<Outline>,
    approx_bytes: usize,
}

struct CacheState {
    entries: HashMap<CacheKey, CachedItem>,
    order: VecDeque<CacheKey>,
    total_bytes: usize,
    hits: u64,
    misses: u64,
    evictions: u64,
}

impl CacheState {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
        }
    }

    fn touch(&mut self, key: &CacheKey) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
    }

    fn evict_if_needed(&mut self) {
        while self.entries.len() > MAX_CACHE_ENTRIES || self.total_bytes > MAX_CACHE_BYTES {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
                self.evictions += 1;
            }
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CacheMetrics {
    pub entries: usize,
    pub approx_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub max_entries: usize,
    pub max_bytes: usize,
}

fn global_cache() -> &'static Mutex<CacheState> {
    static CACHE: OnceLock<Mutex<CacheState>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CacheState::new()))
}

fn estimate_outline_bytes(o: &Outline) -> usize {
    std::mem::size_of::<Outline>()
        + o.path.capacity() * 2
        + o.file_hash.capacity() * 2
        + o.symbols.capacity() * std::mem::size_of::<crate::lang::Symbol>()
        + o.symbols
            .iter()
            .map(|s| {
                s.name.capacity()
                    + s.qualified_name.capacity()
                    + s.signature.capacity()
                    + s.symbol_hash.capacity()
            })
            .sum::<usize>()
        + o.syntax_errors.capacity() * std::mem::size_of::<crate::error::SyntaxErrorInfo>()
        + o.syntax_errors
            .iter()
            .map(|s| s.kind.capacity() + s.snippet.capacity())
            .sum::<usize>()
}

/// Content-addressed outline lookup keyed by `(BLAKE3(source), language, path_label)`.
///
/// Because the key includes the cryptographic BLAKE3 hash of the exact bytes read from disk,
/// external IDE or process edits ALWAYS produce a new key and can never observe stale AST data,
/// even when edits happen within the same filesystem mtime tick with identical byte length.
pub fn index_source_cached(source: &str, lang: Language, path_label: &str) -> Result<Arc<Outline>> {
    let fh = hash::file_hash(source);
    let key = CacheKey {
        file_hash: fh,
        language: lang,
        path_label: path_label.to_string(),
    };

    {
        let mut guard = global_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(item) = guard.entries.get(&key) {
            let arc = item.outline.clone();
            guard.hits += 1;
            guard.touch(&key);
            return Ok(arc);
        }
        guard.misses += 1;
    }

    let outline = Arc::new(index_source(source, lang, path_label)?);
    let approx_bytes = estimate_outline_bytes(&outline);

    {
        let mut guard = global_cache().lock().unwrap_or_else(|e| e.into_inner());
        if !guard.entries.contains_key(&key) {
            guard.total_bytes += approx_bytes;
            guard.entries.insert(
                key.clone(),
                CachedItem {
                    outline: outline.clone(),
                    approx_bytes,
                },
            );
            guard.order.push_back(key);
            guard.evict_if_needed();
        }
    }

    Ok(outline)
}

/// Clear all cached outlines (useful for differential testing and memory pressure reclamation).
pub fn clear_cache() {
    let mut guard = global_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.entries.clear();
    guard.order.clear();
    guard.total_bytes = 0;
}

pub(crate) fn reset_metrics() {
    let mut guard = global_cache().lock().unwrap_or_else(|e| e.into_inner());
    guard.hits = 0;
    guard.misses = 0;
    guard.evictions = 0;
}

/// Snapshot current cache telemetry without exposing source content.
pub fn cache_metrics() -> CacheMetrics {
    let guard = global_cache().lock().unwrap_or_else(|e| e.into_inner());
    CacheMetrics {
        entries: guard.entries.len(),
        approx_bytes: guard.total_bytes,
        hits: guard.hits,
        misses: guard.misses,
        evictions: guard.evictions,
        max_entries: MAX_CACHE_ENTRIES,
        max_bytes: MAX_CACHE_BYTES,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_addressed_cache_hits_on_identical_bytes_and_misses_on_same_length_edit() {
        let s1 = "pub fn calc(x: i32) -> i32 {\n    x + 1\n}\n";
        let s2 = "pub fn calc(x: i32) -> i32 {\n    x + 2\n}\n";
        assert_eq!(s1.len(), s2.len());

        let a = index_source_cached(s1, Language::Rust, "cache_test.rs").unwrap();
        let b = index_source_cached(s1, Language::Rust, "cache_test.rs").unwrap();
        assert!(Arc::ptr_eq(&a, &b));

        // Same byte length, different content -> MUST NOT return stale cached outline!
        let c = index_source_cached(s2, Language::Rust, "cache_test.rs").unwrap();
        assert!(!Arc::ptr_eq(&a, &c));
        assert_ne!(a.file_hash, c.file_hash);
        assert_ne!(a.symbols[0].symbol_hash, c.symbols[0].symbol_hash);
    }
}
