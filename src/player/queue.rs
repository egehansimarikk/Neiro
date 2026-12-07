//! Play queue with shuffle and repeat. Items are kept in their original order; `order` is the
//! play order (identity or a shuffle) and `cursor` points into it.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum RepeatMode {
    #[default]
    Off,
    All,
    One,
}

impl RepeatMode {
    /// Off → All → One → Off, as the repeat button cycles.
    pub fn next(self) -> Self {
        match self {
            RepeatMode::Off => RepeatMode::All,
            RepeatMode::All => RepeatMode::One,
            RepeatMode::One => RepeatMode::Off,
        }
    }

    pub fn as_index(self) -> i32 {
        match self {
            RepeatMode::Off => 0,
            RepeatMode::All => 1,
            RepeatMode::One => 2,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PlayQueue<T> {
    items: Vec<T>,
    order: Vec<usize>,
    cursor: Option<usize>,
    shuffle: bool,
    repeat: RepeatMode,
    rng: u64,
}

impl<T> Default for PlayQueue<T> {
    fn default() -> Self {
        Self::new(0x9E37_79B9_7F4A_7C15)
    }
}

impl<T> PlayQueue<T> {
    /// `seed` drives the shuffle; any value works (zero is remapped).
    pub fn new(seed: u64) -> Self {
        Self {
            items: Vec::new(),
            order: Vec::new(),
            cursor: None,
            shuffle: false,
            repeat: RepeatMode::Off,
            rng: seed.max(1),
        }
    }

    /// Replace the queue and start at `start` (an index into `items`). With shuffle on, the
    /// starting item plays first and the rest follow in random order.
    pub fn replace(&mut self, items: Vec<T>, start: usize) {
        self.items = items;
        if self.items.is_empty() {
            self.order.clear();
            self.cursor = None;
            return;
        }
        let start = start.min(self.items.len() - 1);
        self.rebuild_order(start);
    }

    /// Add items after the ones queued (a radio that arrives or continues). With shuffle on
    /// they are shuffled among themselves and still play last.
    pub fn append(&mut self, items: Vec<T>) {
        let first = self.items.len();
        self.items.extend(items);
        let mut added: Vec<usize> = (first..self.items.len()).collect();
        if self.shuffle {
            self.shuffle_indices(&mut added);
        }
        self.order.extend(added);
        if self.cursor.is_none() && !self.order.is_empty() {
            self.cursor = Some(0);
        }
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> RepeatMode {
        self.repeat
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode) {
        self.repeat = repeat;
    }

    /// Toggle shuffle while keeping the current item playing.
    pub fn set_shuffle(&mut self, shuffle: bool) {
        if self.shuffle == shuffle {
            return;
        }
        self.shuffle = shuffle;
        if let Some(current) = self.current_item_index() {
            self.rebuild_order(current);
        }
    }

    pub fn current(&self) -> Option<&T> {
        self.current_item_index().and_then(|i| self.items.get(i))
    }

    /// Position of the current item in play order.
    pub fn position(&self) -> Option<usize> {
        self.cursor
    }

    /// Items in play order, for the "Up next" list.
    pub fn in_play_order(&self) -> impl Iterator<Item = &T> {
        self.order.iter().filter_map(|&i| self.items.get(i))
    }

    /// Advance. `auto` is true when the previous track finished by itself (repeat-one then
    /// replays it). Returns `None` at the end of the queue with repeat off.
    pub fn advance(&mut self, auto: bool) -> Option<&T> {
        let cursor = self.cursor?;
        if auto && self.repeat == RepeatMode::One {
            return self.current();
        }
        let next = cursor + 1;
        if next < self.order.len() {
            self.cursor = Some(next);
        } else if self.repeat != RepeatMode::Off {
            self.cursor = Some(0);
        } else {
            return None;
        }
        self.current()
    }

    /// The play-order position `advance(true)` would move to, without moving. Used to preload
    /// the follow-up track for gapless playback and crossfades.
    pub fn peek_auto_next(&self) -> Option<usize> {
        let cursor = self.cursor?;
        if self.repeat == RepeatMode::One {
            Some(cursor)
        } else if cursor + 1 < self.order.len() {
            Some(cursor + 1)
        } else if self.repeat == RepeatMode::All {
            Some(0)
        } else {
            None
        }
    }

    /// The item at a play-order position.
    pub fn at(&self, position: usize) -> Option<&T> {
        self.order.get(position).and_then(|&i| self.items.get(i))
    }

    /// Step back one item (wraps around only with repeat on).
    pub fn previous(&mut self) -> Option<&T> {
        let cursor = self.cursor?;
        self.cursor = Some(match cursor {
            0 if self.repeat != RepeatMode::Off => self.order.len() - 1,
            0 => 0,
            c => c - 1,
        });
        self.current()
    }

    /// Jump to a position in play order (clicking an item in the queue).
    pub fn jump_to(&mut self, position: usize) -> Option<&T> {
        if position < self.order.len() {
            self.cursor = Some(position);
        }
        self.current()
    }

    fn current_item_index(&self) -> Option<usize> {
        self.cursor.and_then(|c| self.order.get(c).copied())
    }

    fn rebuild_order(&mut self, start: usize) {
        let n = self.items.len();
        if self.shuffle {
            let mut rest: Vec<usize> = (0..n).filter(|&i| i != start).collect();
            self.shuffle_indices(&mut rest);
            self.order = std::iter::once(start).chain(rest).collect();
            self.cursor = Some(0);
        } else {
            self.order = (0..n).collect();
            self.cursor = Some(start);
        }
    }

    /// Fisher–Yates.
    fn shuffle_indices(&mut self, indices: &mut [usize]) {
        for i in (1..indices.len()).rev() {
            let j = (self.next_random() % (i as u64 + 1)) as usize;
            indices.swap(i, j);
        }
    }

    /// xorshift64* — plenty for shuffling a playlist, no extra dependency.
    fn next_random(&mut self) -> u64 {
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peeks_at_what_plays_next_automatically() {
        let mut q = PlayQueue::new(5);
        q.replace(vec!['a', 'b', 'c'], 1);
        assert_eq!(q.peek_auto_next(), Some(2));
        assert_eq!(q.at(2), Some(&'c'));
        q.jump_to(2);
        assert_eq!(q.peek_auto_next(), None);
        q.set_repeat(RepeatMode::All);
        assert_eq!(q.peek_auto_next(), Some(0));
        q.set_repeat(RepeatMode::One);
        assert_eq!(q.peek_auto_next(), Some(2));
        // Peeking agrees with advancing.
        q.set_repeat(RepeatMode::All);
        let peeked = q.peek_auto_next();
        q.advance(true);
        assert_eq!(q.position(), peeked);
    }

    fn queue(n: usize) -> PlayQueue<usize> {
        let mut q = PlayQueue::new(42);
        q.replace((0..n).collect(), 0);
        q
    }

    #[test]
    fn plays_in_order_and_stops_at_the_end() {
        let mut q = queue(3);
        assert_eq!(q.current(), Some(&0));
        assert_eq!(q.advance(true), Some(&1));
        assert_eq!(q.advance(true), Some(&2));
        assert_eq!(q.advance(true), None);
        assert_eq!(q.current(), Some(&2));
    }

    #[test]
    fn repeat_all_wraps_and_repeat_one_replays_only_automatically() {
        let mut q = queue(2);
        q.set_repeat(RepeatMode::All);
        q.advance(false);
        assert_eq!(q.advance(true), Some(&0));
        assert_eq!(q.previous(), Some(&1));

        q.set_repeat(RepeatMode::One);
        assert_eq!(q.advance(true), Some(&1));
        assert_eq!(q.advance(false), Some(&0));
    }

    #[test]
    fn previous_clamps_at_start_without_repeat() {
        let mut q = queue(3);
        assert_eq!(q.previous(), Some(&0));
    }

    #[test]
    fn shuffle_keeps_current_first_and_is_a_permutation() {
        let mut q = queue(20);
        q.jump_to(7);
        q.set_shuffle(true);
        assert_eq!(q.current(), Some(&7));
        assert_eq!(q.position(), Some(0));
        let mut order: Vec<usize> = q.in_play_order().copied().collect();
        assert_ne!(order, (0..20).collect::<Vec<_>>());
        order.sort_unstable();
        assert_eq!(order, (0..20).collect::<Vec<_>>());

        q.advance(false);
        let playing = *q.current().unwrap();
        q.set_shuffle(false);
        assert_eq!(q.current(), Some(&playing));
        assert_eq!(q.position(), Some(playing));
    }

    #[test]
    fn empty_queue_is_inert() {
        let mut q: PlayQueue<u8> = PlayQueue::default();
        q.replace(Vec::new(), 3);
        assert_eq!(q.current(), None);
        assert_eq!(q.advance(false), None);
        assert_eq!(q.previous(), None);
        assert_eq!(q.jump_to(0), None);
    }

    #[test]
    fn appended_items_play_after_the_queued_ones() {
        let mut q = queue(2);
        q.jump_to(1);
        q.append(vec![2, 3]);
        assert_eq!(q.current(), Some(&1));
        assert_eq!(q.advance(true), Some(&2));

        let mut q = queue(5);
        q.set_shuffle(true);
        q.append((5..25).collect());
        let order: Vec<usize> = q.in_play_order().copied().collect();
        assert_eq!(q.current(), Some(&0));
        assert!(order[..5].iter().all(|&i| i < 5));
        assert!(order[5..].iter().all(|&i| i >= 5));
        assert_eq!(order.len(), 25);

        let mut empty: PlayQueue<u8> = PlayQueue::default();
        empty.append(vec![7]);
        assert_eq!(empty.current(), Some(&7));
    }

    #[test]
    fn repeat_cycles() {
        assert_eq!(RepeatMode::Off.next(), RepeatMode::All);
        assert_eq!(RepeatMode::All.next(), RepeatMode::One);
        assert_eq!(RepeatMode::One.next(), RepeatMode::Off);
    }
}
