//! Multi-selection as a bitset (125 KB per million files; select-all is cheap).

#[derive(Default, Clone)]
pub struct Marks {
    bits: Vec<u64>,
    count: usize,
}

impl Marks {
    pub fn clear(&mut self) {
        self.bits.clear();
        self.count = 0;
    }
    pub fn len(&self) -> usize {
        self.count
    }
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
    pub fn contains(&self, i: usize) -> bool {
        self.bits
            .get(i / 64)
            .is_some_and(|w| w & (1 << (i % 64)) != 0)
    }
    pub fn set(&mut self, i: usize, on: bool) {
        if self.bits.len() <= i / 64 {
            if !on {
                return;
            }
            self.bits.resize(i / 64 + 1, 0);
        }
        let w = &mut self.bits[i / 64];
        let m = 1u64 << (i % 64);
        if (*w & m != 0) != on {
            *w ^= m;
            if on { self.count += 1 } else { self.count -= 1 }
        }
    }
    pub fn toggle(&mut self, i: usize) {
        self.set(i, !self.contains(i));
    }
    /// Mark the inclusive range `a..=b` (in either order).
    pub fn set_range(&mut self, a: usize, b: usize) {
        for i in a.min(b)..=a.max(b) {
            self.set(i, true);
        }
    }
    pub fn select_all(&mut self, n: usize) {
        self.bits = vec![u64::MAX; n / 64];
        if !n.is_multiple_of(64) {
            self.bits.push((1u64 << (n % 64)) - 1);
        }
        self.count = n;
    }
    pub fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.bits.iter().enumerate().flat_map(|(wi, &w)| {
            let mut w = w;
            std::iter::from_fn(move || {
                if w == 0 {
                    return None;
                }
                let b = w.trailing_zeros() as usize;
                w &= w - 1;
                Some(wi * 64 + b)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitset() {
        let mut m = Marks::default();
        m.set_range(70, 3);
        assert_eq!(m.len(), 68);
        m.toggle(5);
        assert!(!m.contains(5) && m.contains(70) && !m.contains(71));
        assert_eq!(m.iter().take(3).collect::<Vec<_>>(), [3, 4, 6]);
        m.select_all(130);
        assert_eq!(
            (m.len(), m.iter().count(), m.iter().last()),
            (130, 130, Some(129))
        );
        m.set(500, false);
        m.clear();
        assert!(m.is_empty() && !m.contains(3));
    }
}
