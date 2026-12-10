// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashMap;
use std::mem;

#[derive(Debug)]
struct CacheEntry<V> {
    stamp: u64,
    dirty: bool,
    val: V,
}

#[derive(Debug)]
struct TableCacheRest<V> {
    entries: HashMap<u64, CacheEntry<V>>,
    capacity: usize,
    dirty_count: usize,
    clock: u64,
}

impl<V> TableCacheRest<V> {
    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn swap_mru(
        &mut self,
        mru_k: &mut u64,
        mru_entry: &mut CacheEntry<V>,
        key: u64,
        mut entry: CacheEntry<V>,
    ) {
        entry.stamp = self.tick();
        let prev_k = mem::replace(mru_k, key);
        let mut prev_entry = mem::replace(mru_entry, entry);
        prev_entry.stamp = self.tick();
        self.entries.insert(prev_k, prev_entry);
    }

    fn evict_lru<E>(&mut self, on_evict: impl FnOnce(u64, &V) -> Result<(), E>) -> Result<(), E> {
        let Some(&lru_key) = self
            .entries
            .iter()
            .min_by_key(|(_, e)| e.stamp)
            .map(|(k, _)| k)
        else {
            return Ok(());
        };
        if self.entries[&lru_key].dirty {
            on_evict(lru_key, &self.entries[&lru_key].val)?;
        }
        if let Some(evicted) = self.entries.remove(&lru_key)
            && evicted.dirty
        {
            self.dirty_count -= 1;
        }
        Ok(())
    }

    fn replace_mru<E>(
        &mut self,
        mru_k: &mut u64,
        mru_entry: &mut CacheEntry<V>,
        key: u64,
        mut new_entry: CacheEntry<V>,
        on_evict: impl FnOnce(u64, &V) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.capacity == 1 {
            if mru_entry.dirty {
                on_evict(*mru_k, &mru_entry.val)?;
                self.dirty_count -= 1;
            }
            if new_entry.dirty {
                self.dirty_count += 1;
            }
            new_entry.stamp = self.tick();
            *mru_k = key;
            *mru_entry = new_entry;
            return Ok(());
        }
        if self.entries.len() + 1 >= self.capacity {
            self.evict_lru(on_evict)?;
        }
        if new_entry.dirty {
            self.dirty_count += 1;
        }
        self.swap_mru(mru_k, mru_entry, key, new_entry);
        Ok(())
    }
}

/// Bounded writeback LRU cache keyed by host cluster offset, with a direct
/// 1-entry MRU front slot to avoid hashing on repeated hits to the active table.
#[derive(Debug)]
pub(super) struct TableCache<V> {
    mru: Option<(u64, CacheEntry<V>)>,
    rest: TableCacheRest<V>,
}

impl<V> TableCache<V> {
    pub(super) fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            mru: None,
            rest: TableCacheRest {
                entries: HashMap::with_capacity(capacity.saturating_sub(1)),
                capacity,
                dirty_count: 0,
                clock: 0,
            },
        }
    }

    #[cfg(test)]
    pub(super) fn dirty_count(&self) -> usize {
        self.rest.dirty_count
    }

    #[cfg(test)]
    pub(super) fn get_mut(&mut self, key: u64) -> Option<&mut V> {
        let (mru_k, mru_entry) = self.mru.as_mut()?;
        if *mru_k != key {
            let entry = self.rest.entries.remove(&key)?;
            self.rest.swap_mru(mru_k, mru_entry, key, entry);
        }
        Some(&mut mru_entry.val)
    }

    #[inline]
    pub(super) fn mark_dirty(&mut self, key: u64) {
        if let Some((k, entry)) = &mut self.mru
            && *k == key
        {
            if !entry.dirty {
                entry.dirty = true;
                self.rest.dirty_count += 1;
            }
            return;
        }
        if let Some(entry) = self.rest.entries.get_mut(&key)
            && !entry.dirty
        {
            entry.dirty = true;
            self.rest.dirty_count += 1;
        }
    }

    pub(super) fn insert_with_evict<E>(
        &mut self,
        key: u64,
        val: V,
        dirty: bool,
        on_evict: impl FnOnce(u64, &V) -> Result<(), E>,
    ) -> Result<&mut V, E> {
        let mut new_entry = CacheEntry {
            stamp: 0,
            dirty,
            val,
        };
        let Some((ref mut mru_k, ref mut mru_entry)) = self.mru else {
            new_entry.stamp = self.rest.tick();
            if dirty {
                self.rest.dirty_count += 1;
            }
            return Ok(&mut self.mru.insert((key, new_entry)).1.val);
        };
        if *mru_k == key {
            if mru_entry.dirty != dirty {
                if dirty {
                    self.rest.dirty_count += 1;
                } else {
                    self.rest.dirty_count -= 1;
                }
            }
            new_entry.stamp = self.rest.tick();
            *mru_entry = new_entry;
            return Ok(&mut mru_entry.val);
        }
        if let Some(old) = self.rest.entries.remove(&key) {
            if old.dirty {
                self.rest.dirty_count -= 1;
            }
            if dirty {
                self.rest.dirty_count += 1;
            }
            self.rest.swap_mru(mru_k, mru_entry, key, new_entry);
            return Ok(&mut mru_entry.val);
        }
        self.rest
            .replace_mru(mru_k, mru_entry, key, new_entry, on_evict)?;
        Ok(&mut mru_entry.val)
    }

    #[inline]
    pub(super) fn get_or_load<E>(
        &mut self,
        key: u64,
        load: impl FnOnce() -> Result<V, E>,
        on_evict: impl FnOnce(u64, &V) -> Result<(), E>,
    ) -> Result<&mut V, E> {
        let Some((ref mut mru_k, ref mut mru_entry)) = self.mru else {
            let val = load()?;
            let stamp = self.rest.tick();
            return Ok(&mut self
                .mru
                .insert((
                    key,
                    CacheEntry {
                        stamp,
                        dirty: false,
                        val,
                    },
                ))
                .1
                .val);
        };
        if *mru_k == key {
            return Ok(&mut mru_entry.val);
        }
        if let Some(entry) = self.rest.entries.remove(&key) {
            self.rest.swap_mru(mru_k, mru_entry, key, entry);
            return Ok(&mut mru_entry.val);
        }
        let new_entry = CacheEntry {
            stamp: 0,
            dirty: false,
            val: load()?,
        };
        self.rest
            .replace_mru(mru_k, mru_entry, key, new_entry, on_evict)?;
        Ok(&mut mru_entry.val)
    }

    pub(super) fn flush_dirty<E>(
        &mut self,
        mut write: impl FnMut(u64, &V) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.rest.dirty_count == 0 {
            return Ok(());
        }
        let mut keys: Vec<u64> = self
            .rest
            .entries
            .iter()
            .filter_map(|(&k, e)| e.dirty.then_some(k))
            .collect();
        if let Some((k, e)) = &self.mru
            && e.dirty
        {
            keys.push(*k);
        }
        keys.sort_unstable();
        for key in keys {
            if let Some((k, entry)) = &mut self.mru
                && *k == key
            {
                write(key, &entry.val)?;
                entry.dirty = false;
                self.rest.dirty_count -= 1;
            } else if let Some(entry) = self.rest.entries.get_mut(&key) {
                write(key, &entry.val)?;
                entry.dirty = false;
                self.rest.dirty_count -= 1;
            }
        }
        Ok(())
    }
}
