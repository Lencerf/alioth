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

#[derive(Debug)]
struct CacheEntry<V> {
    stamp: u64,
    dirty: bool,
    val: V,
}

/// Bounded writeback LRU cache keyed by host cluster offset.
#[derive(Debug)]
pub(super) struct TableCache<V> {
    entries: HashMap<u64, CacheEntry<V>>,
    capacity: usize,
    dirty_count: usize,
    clock: u64,
}

impl<V> TableCache<V> {
    pub(super) fn new(capacity: usize) -> Self {
        assert!(capacity > 0);
        Self {
            entries: HashMap::with_capacity(capacity),
            capacity,
            dirty_count: 0,
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    #[cfg(test)]
    pub(super) fn dirty_count(&self) -> usize {
        self.dirty_count
    }

    pub(super) fn get_mut(&mut self, key: u64) -> Option<&mut V> {
        let now = self.tick();
        let entry = self.entries.get_mut(&key)?;
        entry.stamp = now;
        Some(&mut entry.val)
    }

    pub(super) fn mark_dirty(&mut self, key: u64) {
        if let Some(entry) = self.entries.get_mut(&key)
            && !entry.dirty
        {
            entry.dirty = true;
            self.dirty_count += 1;
        }
    }

    pub(super) fn insert_with_evict<E>(
        &mut self,
        key: u64,
        val: V,
        dirty: bool,
        on_evict: impl FnOnce(u64, &V) -> Result<(), E>,
    ) -> Result<&mut V, E> {
        if !self.entries.contains_key(&key)
            && self.entries.len() >= self.capacity
            && let Some(&lru_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.stamp)
                .map(|(k, _)| k)
        {
            if self.entries[&lru_key].dirty {
                on_evict(lru_key, &self.entries[&lru_key].val)?;
            }
            if let Some(evicted) = self.entries.remove(&lru_key)
                && evicted.dirty
            {
                self.dirty_count -= 1;
            }
        }
        if let Some(existing) = self.entries.get(&key)
            && existing.dirty
        {
            self.dirty_count -= 1;
        }
        if dirty {
            self.dirty_count += 1;
        }
        let now = self.tick();
        Ok(&mut self
            .entries
            .entry(key)
            .insert_entry(CacheEntry {
                stamp: now,
                dirty,
                val,
            })
            .into_mut()
            .val)
    }

    pub(super) fn get_or_load<E>(
        &mut self,
        key: u64,
        load: impl FnOnce() -> Result<V, E>,
        on_evict: impl FnOnce(u64, &V) -> Result<(), E>,
    ) -> Result<&mut V, E> {
        if self.entries.contains_key(&key) {
            return Ok(self.get_mut(key).unwrap());
        }
        let val = load()?;
        self.insert_with_evict(key, val, false, on_evict)
    }

    pub(super) fn flush_dirty<E>(
        &mut self,
        mut write: impl FnMut(u64, &V) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.dirty_count == 0 {
            return Ok(());
        }
        let mut keys: Vec<u64> = self
            .entries
            .iter()
            .filter_map(|(&k, e)| e.dirty.then_some(k))
            .collect();
        keys.sort_unstable();
        for key in keys {
            let entry = self.entries.get_mut(&key).unwrap();
            write(key, &entry.val)?;
            entry.dirty = false;
            self.dirty_count -= 1;
        }
        Ok(())
    }
}
