// Two level cache hierarchy
// on collision in primary level, the old level will be demoted into second level, evicting the second.
pub struct TwoLevelCache<K, V, const PRIMARY: usize, const SECONDARY: usize> {
    primary: [Option<(K, V)>; PRIMARY],
    secondary: [Option<(K, V)>; SECONDARY],
}

impl<K, V, const PRIMARY: usize, const SECONDARY: usize> Default
    for TwoLevelCache<K, V, PRIMARY, SECONDARY>
where
    K: Copy + Eq,
    V: Copy,
{
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, const PRIMARY: usize, const SECONDARY: usize> TwoLevelCache<K, V, PRIMARY, SECONDARY>
where
    K: Copy + Eq,
    V: Copy,
{
    pub const fn new() -> Self {
        Self {
            primary: [None; PRIMARY],
            secondary: [None; SECONDARY],
        }
    }

    pub fn get(&self, key: &K, primary: usize, secondary: usize) -> Option<V> {
        let primary = self.primary[primary & (PRIMARY - 1)];
        if let Some((candidate, value)) = primary
            && candidate == *key
        {
            return Some(value);
        }
        let secondary = self.secondary[secondary & (SECONDARY - 1)];
        if let Some((candidate, value)) = secondary
            && candidate == *key
        {
            return Some(value);
        }
        None
    }

    pub fn insert(&mut self, key: K, value: V, primary: usize, secondary: usize) {
        let primary_index = primary & (PRIMARY - 1);
        if let Some(entry) = self.primary[primary_index] {
            self.secondary[secondary & (SECONDARY - 1)] = Some(entry);
        }
        self.primary[primary_index] = Some((key, value));
    }

    pub fn clear(&mut self) {
        self.primary = [None; PRIMARY];
        self.secondary = [None; SECONDARY];
    }
}
