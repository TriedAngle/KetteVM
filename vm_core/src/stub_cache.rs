use structures::TwoLevelCache;

const PRIMARY: usize = 4096;
const SECONDARY: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    name: u64,
    map: u64,
}

/// Fixed-size `(name, map) -> handler` cache.
pub struct StubCache {
    table: TwoLevelCache<Key, u64, PRIMARY, SECONDARY>,
}

impl StubCache {
    pub fn new() -> Self {
        Self {
            table: TwoLevelCache::new(),
        }
    }

    pub fn get(&self, name: u64, map: u64, primary: usize, secondary: usize) -> Option<u64> {
        self.table.get(&Key { name, map }, primary, secondary)
    }

    pub fn insert(&mut self, name: u64, map: u64, handler: u64, primary: usize, secondary: usize) {
        self.table
            .insert(Key { name, map }, handler, primary, secondary);
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }
}

impl Default for StubCache {
    fn default() -> Self {
        Self::new()
    }
}
