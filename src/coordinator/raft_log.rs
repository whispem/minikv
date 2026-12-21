//! The Raft log in memory: the entries after the last snapshot.
//!
//! Entries up to `base_index` are in the snapshot of the state machine and no
//! longer in the log; `base_term` is the term of entry `base_index`, which
//! the consistency check of AppendEntries still needs. A log that was never
//! compacted has base 0, term 0.

use crate::common::raft::LogEntry;

#[derive(Debug, Default)]
pub struct RaftLog {
    base_index: u64,
    base_term: u64,
    entries: Vec<LogEntry>,
}

impl RaftLog {
    /// A log whose entries follow `base_index`; `entries[0]` has index
    /// `base_index + 1`.
    pub fn new(base_index: u64, base_term: u64, entries: Vec<LogEntry>) -> Self {
        Self {
            base_index,
            base_term,
            entries,
        }
    }

    pub fn base_index(&self) -> u64 {
        self.base_index
    }

    pub fn base_term(&self) -> u64 {
        self.base_term
    }

    pub fn last_index(&self) -> u64 {
        self.base_index + self.entries.len() as u64
    }

    pub fn last_term(&self) -> u64 {
        self.entries
            .last()
            .map_or(self.base_term, |entry| entry.term)
    }

    /// The term of entry `index`, if the log still knows it.
    pub fn term(&self, index: u64) -> Option<u64> {
        if index == self.base_index {
            return Some(self.base_term);
        }
        self.get(index).map(|entry| entry.term)
    }

    pub fn get(&self, index: u64) -> Option<&LogEntry> {
        let position = index.checked_sub(self.base_index + 1)?;
        self.entries.get(usize::try_from(position).ok()?)
    }

    /// Entries `from..=to`, at most `max` of them; empty if `from` is at or
    /// before the base.
    pub fn slice(&self, from: u64, to: u64, max: usize) -> Vec<LogEntry> {
        if from <= self.base_index || from > to {
            return Vec::new();
        }
        let start = (from - self.base_index - 1) as usize;
        let end = ((to - self.base_index) as usize)
            .min(self.entries.len())
            .min(start.saturating_add(max));
        self.entries
            .get(start..end)
            .map(<[LogEntry]>::to_vec)
            .unwrap_or_default()
    }

    pub fn entries(&self) -> &[LogEntry] {
        &self.entries
    }

    pub fn push(&mut self, entry: LogEntry) {
        self.entries.push(entry);
    }

    pub fn extend(&mut self, entries: Vec<LogEntry>) {
        self.entries.extend(entries);
    }

    /// Drops entry `index` and the entries after it; `index` must follow the
    /// base.
    pub fn truncate_from(&mut self, index: u64) {
        if let Some(position) = index.checked_sub(self.base_index + 1) {
            self.entries.truncate(position as usize);
        }
    }

    /// Drops the entries up to `index`, which become part of the snapshot.
    pub fn compact(&mut self, index: u64, term: u64) {
        if index <= self.base_index {
            return;
        }
        let drop = ((index - self.base_index) as usize).min(self.entries.len());
        self.entries.drain(..drop);
        self.base_index = index;
        self.base_term = term;
    }

    /// Replaces the whole log with a snapshot of entry `index`.
    pub fn reset(&mut self, index: u64, term: u64) {
        self.entries.clear();
        self.base_index = index;
        self.base_term = term;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(term: u64, index: u64) -> LogEntry {
        LogEntry {
            term,
            index,
            data: Vec::new(),
        }
    }

    #[test]
    fn indexes_count_from_the_base() {
        let mut log = RaftLog::new(10, 2, vec![entry(2, 11), entry(3, 12), entry(3, 13)]);
        assert_eq!((log.last_index(), log.last_term()), (13, 3));
        assert_eq!(log.term(10), Some(2));
        assert_eq!(log.term(9), None);
        assert_eq!(log.term(12), Some(3));
        assert_eq!(log.term(14), None);
        assert_eq!(log.slice(11, 13, 2).len(), 2);
        assert!(log.slice(10, 13, 9).is_empty());

        log.compact(12, 3);
        assert_eq!((log.base_index(), log.entries().len()), (12, 1));
        assert_eq!(log.get(13).map(|e| e.index), Some(13));

        log.truncate_from(13);
        assert_eq!((log.last_index(), log.last_term()), (12, 3));

        log.reset(20, 4);
        assert_eq!((log.last_index(), log.last_term()), (20, 4));
    }
}
