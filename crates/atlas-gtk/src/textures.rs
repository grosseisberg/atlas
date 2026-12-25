//! Decoded images kept in memory up to a number of bytes (ADR-048, ADR-059).

use std::collections::HashMap;
use std::hash::Hash;

use relm4::gtk::{gdk, prelude::*};

/// Textures by key; the least recently used ones are dropped first.
pub struct Textures<K> {
    entries: HashMap<K, Entry>,
    bytes: usize,
    budget: usize,
    clock: u64,
}

struct Entry {
    texture: gdk::Texture,
    used: u64,
}

impl<K: Eq + Hash + Clone> Textures<K> {
    pub fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            bytes: 0,
            budget,
            clock: 0,
        }
    }

    pub fn get(&mut self, key: &K) -> Option<gdk::Texture> {
        self.clock += 1;
        let entry = self.entries.get_mut(key)?;
        entry.used = self.clock;
        Some(entry.texture.clone())
    }

    /// Adds a texture, which stays even if it alone exceeds the budget.
    pub fn put(&mut self, key: K, texture: gdk::Texture) {
        self.clock += 1;
        self.bytes += texture_bytes(&texture);
        let used = self.clock;
        if let Some(old) = self.entries.insert(key, Entry { texture, used }) {
            self.bytes = self.bytes.saturating_sub(texture_bytes(&old.texture));
        }
        while self.bytes > self.budget && self.entries.len() > 1 {
            let oldest = self.entries.iter().min_by_key(|(_, e)| e.used);
            let Some(key) = oldest.map(|(k, _)| k.clone()) else {
                break;
            };
            if let Some(old) = self.entries.remove(&key) {
                self.bytes = self.bytes.saturating_sub(texture_bytes(&old.texture));
            }
        }
    }
}

fn texture_bytes(texture: &gdk::Texture) -> usize {
    let side = |v: i32| usize::try_from(v).unwrap_or(0);
    side(texture.width()) * side(texture.height()) * 4
}

#[cfg(test)]
mod tests {
    use super::*;
    use relm4::gtk::glib;

    fn texture(side: i32) -> gdk::Texture {
        let stride = usize::try_from(side).unwrap() * 4;
        let bytes = glib::Bytes::from_owned(vec![0u8; stride * stride / 4]);
        gdk::MemoryTexture::new(side, side, gdk::MemoryFormat::R8g8b8a8, &bytes, stride).upcast()
    }

    #[test]
    fn least_recently_used_textures_are_dropped_first() {
        // Room for two 10 px textures of 400 bytes.
        let mut textures = Textures::new(900);
        textures.put("a", texture(10));
        textures.put("b", texture(10));
        assert!(textures.get(&"a").is_some());
        textures.put("c", texture(10));
        assert!(textures.get(&"b").is_none());
        assert!(textures.get(&"a").is_some() && textures.get(&"c").is_some());
        assert_eq!(textures.bytes, 800);
    }

    #[test]
    fn replacing_counts_once_and_a_large_texture_stays() {
        let mut textures = Textures::new(900);
        textures.put("a", texture(10));
        textures.put("a", texture(10));
        assert_eq!(textures.bytes, 400);
        textures.put("big", texture(100));
        assert!(textures.get(&"a").is_none() && textures.get(&"big").is_some());
    }
}
