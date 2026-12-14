//! The last songs played, so that the radio does not go round in circles.

use std::collections::VecDeque;

/// How many are remembered.
pub const HISTORY_LEN: usize = 50;

/// Video ids, oldest first.
#[derive(Debug, Default)]
pub struct History(VecDeque<String>);

impl History {
    /// A song started (again).
    pub fn played(&mut self, id: &str) {
        self.0.retain(|played| played != id);
        if self.0.len() == HISTORY_LEN {
            self.0.pop_front();
        }
        self.0.push_back(id.to_owned());
    }

    pub fn contains(&self, id: &str) -> bool {
        self.0.iter().any(|played| played == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgets_the_oldest_and_counts_a_replay_once() {
        let mut history = History::default();
        for i in 0..HISTORY_LEN {
            history.played(&i.to_string());
        }
        history.played("0");
        history.played("new");
        // "0" was played again, so "1" is now the oldest.
        assert!(history.contains("0") && history.contains("new"));
        assert!(!history.contains("1") && history.contains("2"));
    }
}
