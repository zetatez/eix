//! Bounded LRU for decoded pixels.
//!
//! Two bounds, because they fail differently: the item count stops a long
//! transcript from pinning hundreds of small icons, and the byte count stops a
//! handful of large photos from pinning the phone's heap. Hand-written because
//! the crate has no LRU dependency, same as the desktop module.

use super::decode::DecodedImage;
use super::Key;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

pub struct Cache {
    order: VecDeque<Key>,
    map: HashMap<Key, Arc<DecodedImage>>,
    bytes: usize,
    max_items: usize,
    max_bytes: usize,
}

impl Cache {
    pub fn new(max_items: usize, max_bytes: usize) -> Self {
        Self {
            order: VecDeque::new(),
            map: HashMap::new(),
            bytes: 0,
            max_items: max_items.max(1),
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Resident pixel bytes.
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// A hit refreshes recency and costs no allocation.
    pub fn get(&mut self, key: &Key) -> Option<Arc<DecodedImage>> {
        if !self.map.contains_key(key) {
            return None;
        }
        if let Some(position) = self.order.iter().position(|seen| seen == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
        self.map.get(key).cloned()
    }

    /// Insert and evict until both bounds hold. An image larger than the whole
    /// byte budget is not cached at all, so one huge file cannot clear the map
    /// and then still occupy it.
    pub fn insert(&mut self, key: Key, image: Arc<DecodedImage>) {
        let size = image.byte_len();
        if size > self.max_bytes {
            return;
        }
        if let Some(previous) = self.map.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.byte_len());
            if let Some(position) = self.order.iter().position(|seen| seen == &key) {
                self.order.remove(position);
            }
        }
        self.order.push_back(key.clone());
        self.bytes += size;
        self.map.insert(key, image);
        while self.map.len() > self.max_items || self.bytes > self.max_bytes {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.map.remove(&oldest) {
                self.bytes = self.bytes.saturating_sub(removed.byte_len());
            }
        }
    }

    /// Drop every entry whose key names another session.
    pub fn retain_session(&mut self, session: &str) {
        let keep: Vec<Key> = self
            .map
            .keys()
            .filter(|key| key.session == session)
            .cloned()
            .collect();
        let mut bytes = 0;
        self.map.retain(|key, image| {
            let keep_this = keep.contains(key);
            if keep_this {
                bytes += image.byte_len();
            }
            keep_this
        });
        self.order.retain(|key| keep.contains(key));
        self.bytes = bytes;
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32) -> Arc<DecodedImage> {
        Arc::new(DecodedImage {
            width,
            height,
            natural: (width, height),
            rgba: vec![0u8; (width * height * 4) as usize],
        })
    }

    fn key(label: &str) -> Key {
        Key::new("s1", label.to_string(), label.as_bytes())
    }

    #[test]
    fn past_the_item_cap_the_oldest_entry_goes() {
        let mut cache = Cache::new(2, 1024 * 1024);
        cache.insert(key("a"), image(1, 1));
        cache.insert(key("b"), image(1, 1));
        cache.insert(key("c"), image(1, 1));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key("a")).is_none(), "oldest evicted");
        assert!(cache.get(&key("c")).is_some());
    }

    #[test]
    fn a_hit_refreshes_recency() {
        let mut cache = Cache::new(2, 1024 * 1024);
        cache.insert(key("a"), image(1, 1));
        cache.insert(key("b"), image(1, 1));
        assert!(cache.get(&key("a")).is_some());
        cache.insert(key("c"), image(1, 1));
        assert!(cache.get(&key("b")).is_none(), "b became the oldest");
        assert!(cache.get(&key("a")).is_some());
    }

    #[test]
    fn the_byte_budget_evicts_even_under_the_item_cap() {
        // Four 10×10 RGBA images are 400 bytes each.
        let mut cache = Cache::new(10, 900);
        cache.insert(key("a"), image(10, 10));
        cache.insert(key("b"), image(10, 10));
        assert_eq!(cache.bytes(), 800);
        cache.insert(key("c"), image(10, 10));
        assert_eq!(cache.len(), 2, "1200 > 900, so the oldest goes");
        assert_eq!(cache.bytes(), 800);
        assert!(cache.get(&key("a")).is_none());
    }

    #[test]
    fn an_image_larger_than_the_budget_is_not_cached() {
        let mut cache = Cache::new(8, 100);
        cache.insert(key("big"), image(10, 10));
        assert_eq!(cache.len(), 0);
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn reinserting_a_key_replaces_it_without_double_counting() {
        let mut cache = Cache::new(8, 1024 * 1024);
        cache.insert(key("a"), image(1, 1));
        cache.insert(key("a"), image(2, 2));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), 2 * 2 * 4);
        assert_eq!(cache.get(&key("a")).expect("kept").width, 2);
    }

    #[test]
    fn only_one_session_survives_retain() {
        let mut cache = Cache::new(8, 1024 * 1024);
        cache.insert(key("a"), image(1, 1));
        cache.insert(Key::new("s2", "b".to_string(), b"b"), image(1, 1));
        cache.retain_session("s2");
        assert_eq!(cache.len(), 1);
        assert!(cache.get(&key("a")).is_none());
        assert!(cache.get(&Key::new("s2", "b".to_string(), b"b")).is_some());
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }
}
