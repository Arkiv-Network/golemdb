//! Forward replay of the first changeset after the target, per item.

use std::collections::HashSet;

use golemdb_storage::{ReadCursor, ReadTransaction, WriteTransaction};

use crate::{CHANGESET_PREFIX_LEN, HistoryError, HistoryTables, Result};

/// Bound the keys and selected payloads held while the writer's cursor is open.
/// The seen set lives across batches and grows with the distinct items.
struct Limits {
    rows: usize,
    bytes: usize,
}

const BATCH: Limits = Limits {
    rows: 4096,
    bytes: 8 * 1024 * 1024,
};

struct Change {
    key: Vec<u8>,
    commit: u64,
    // Only the first occurrence owns bytes. An empty payload means prior absence.
    first_image: Option<Vec<u8>>,
}

impl Change {
    fn item(&self) -> &[u8] {
        &self.key[CHANGESET_PREFIX_LEN..]
    }
}

impl HistoryTables {
    /// Restore each item changed in `(target, head]` once, then discard that
    /// suffix from both history tables. The owner restores the live row using
    /// the same writer. It must abort the whole transaction on any error.
    pub fn rewind<W: WriteTransaction, E: From<HistoryError>>(
        &self,
        tx: &mut W,
        target: u64,
        head: u64,
        restore: impl FnMut(&mut W, &[u8], Option<&[u8]>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        self.replay(tx, target, head, BATCH, restore)
    }

    fn replay<W: WriteTransaction, E: From<HistoryError>>(
        &self,
        tx: &mut W,
        target: u64,
        head: u64,
        limits: Limits,
        mut restore: impl FnMut(&mut W, &[u8], Option<&[u8]>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if target >= head {
            return Ok(());
        }
        let mut seen = HashSet::new();
        loop {
            // Deleting every scanned key lets the next seek resume even in
            // the middle of a commit. No cursor crosses a write.
            let changes = self.read_batch(tx, target + 1, head, &limits, &mut seen)?;
            if changes.is_empty() {
                return Ok(());
            }
            let mut firsts: Vec<_> = changes
                .iter()
                .filter_map(|change| change.first_image.as_deref().map(|bytes| (change, bytes)))
                .collect();
            firsts.sort_unstable_by_key(|(change, _)| change.item());
            for (change, bytes) in firsts {
                self.trim_history(tx, target, head, change)?;
                restore(tx, change.item(), (!bytes.is_empty()).then_some(bytes))?;
            }
            for change in changes {
                if !tx
                    .delete(self.changeset, &change.key)
                    .map_err(HistoryError::from)?
                {
                    return Err(HistoryError::MissingPreimage {
                        table: self.changeset,
                        key: change.item().to_vec(),
                        commit: change.commit,
                    }
                    .into());
                }
            }
        }
    }

    fn read_batch(
        &self,
        tx: &impl ReadTransaction,
        first_commit: u64,
        head: u64,
        limits: &Limits,
        seen: &mut HashSet<Vec<u8>>,
    ) -> Result<Vec<Change>> {
        let mut cursor = tx.cursor(self.changeset, &first_commit.to_be_bytes())?;
        let mut changes = Vec::new();
        let mut used = 0;
        while changes.len() < limits.rows {
            let change = cursor.with_next(|row| -> Result<_> {
                let Some((key, value)) = row else {
                    return Ok(None);
                };
                let commit = self.changeset_commit(key)?;
                if commit > head {
                    return Ok(None);
                }
                let item = &key[CHANGESET_PREFIX_LEN..];
                let first = !seen.contains(item);
                let size = key.len() + if first { value.len() } else { 0 };
                // Allow a single oversized row so every batch makes progress.
                if !changes.is_empty() && used + size > limits.bytes {
                    return Ok(None);
                }
                used += size;
                let first_image = first.then(|| {
                    seen.insert(item.to_vec());
                    value.to_vec()
                });
                Ok(Some(Change {
                    key: key.to_vec(),
                    commit,
                    first_image,
                }))
            })??;
            let Some(change) = change else { break };
            changes.push(change);
        }
        Ok(changes)
    }

    fn trim_history(
        &self,
        tx: &mut impl WriteTransaction,
        target: u64,
        head: u64,
        change: &Change,
    ) -> Result<()> {
        let item = change.item();
        let mut commits = self.read_commits(tx, item)?;
        match commits.first_after(target) {
            Some(commit) if commit == change.commit => {}
            Some(commit) if commit < change.commit => {
                return Err(HistoryError::MissingPreimage {
                    table: self.changeset,
                    key: item.to_vec(),
                    commit,
                });
            }
            _ => {
                return Err(HistoryError::MissingCommit {
                    table: self.history,
                    key: item.to_vec(),
                    commit: change.commit,
                });
            }
        }
        commits.remove_range(change.commit, head);
        self.write_commits(tx, item, &commits)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use golemdb_storage::{MemoryStore, Store, Table, scan_prefix};
    use proptest::prelude::*;

    use super::*;
    use crate::{CommitSet, changeset_key};

    const HISTORY: HistoryTables = HistoryTables::new(Table("History"), Table("Changes"));

    proptest! {
        #[test]
        fn forward_replay_matches_reverse_undo(
            log in prop::collection::vec((0u8..8, prop::option::of(any::<u8>())), 1..60),
            target in 0u64..60, rows in 1usize..10, bytes in 1usize..80,
        ) {
            let db = MemoryStore::new();
            let mut tx = db.begin_write().unwrap();
            let head = log.len() as u64;
            let target = target.min(head);
            let mut expected = BTreeMap::new();
            for (i, (item, value)) in log.iter().enumerate().rev() {
                if i as u64 >= target {
                    expected.insert(*item, *value);
                }
            }
            for (i, (item, value)) in log.iter().enumerate() {
                let preimage = value.as_ref().map(std::slice::from_ref);
                HISTORY.record(&mut tx, &[*item], i as u64 + 1, preimage).unwrap();
            }
            let mut restored = BTreeMap::new();
            HISTORY.replay(&mut tx, target, head, Limits { rows, bytes }, |_, key, value| {
                assert!(restored.insert(key[0], value.map(|v| v[0])).is_none());
                Ok::<_, HistoryError>(())
            }).unwrap();
            prop_assert_eq!(restored, expected);
            for item in 0..8 {
                let kept: CommitSet = log.iter().take(target as usize).enumerate()
                    .filter(|(_, (key, _))| *key == item)
                    .map(|(i, _)| i as u64 + 1).collect();
                prop_assert_eq!(HISTORY.read_commits(&tx, &[item]).unwrap(), kept);
            }
            let remaining = scan_prefix(&tx, HISTORY.changeset, vec![]).unwrap()
                .collect::<golemdb_storage::Result<Vec<_>>>().unwrap();
            let retained: Vec<_> = log.iter().take(target as usize).enumerate()
                .map(|(i, (key, value))| (changeset_key(i as u64 + 1, &[*key]), value.as_slice().to_vec()))
                .collect();
            prop_assert_eq!(remaining, retained);
        }
    }

    #[test]
    fn batches_split_commits_and_only_copy_first_images() {
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        let target = u32::MAX as u64;
        let large = [1; 1024];
        for key in 0..=u8::MAX {
            HISTORY.record(&mut tx, &[key], target, None).unwrap();
            HISTORY
                .record(&mut tx, &[key], target + 1, Some(&large))
                .unwrap();
            HISTORY
                .record(&mut tx, &[key], u64::MAX, Some(&large))
                .unwrap();
        }
        let limits = Limits { rows: 5, bytes: 64 };
        let mut seen = HashSet::new();
        let batch = HISTORY
            .read_batch(&tx, target + 1, u64::MAX, &limits, &mut seen)
            .unwrap();
        assert_eq!(batch.len(), 1);
        assert_eq!(seen.len(), 1);
        seen.extend((0..=u8::MAX).map(|key| vec![key]));
        let batch = HISTORY
            .read_batch(&tx, u64::MAX, u64::MAX, &limits, &mut seen)
            .unwrap();
        assert_eq!(batch.len(), limits.rows);
        assert!(batch.iter().all(|change| change.first_image.is_none()));

        let mut restored = HashSet::new();
        HISTORY
            .replay(&mut tx, target, u64::MAX, limits, |_, key, value| {
                assert!(restored.insert(key[0]));
                assert_eq!(value, Some(large.as_slice()));
                Ok::<_, HistoryError>(())
            })
            .unwrap();
        assert_eq!(restored.len(), 256);
        for key in 0..=u8::MAX {
            assert_eq!(
                HISTORY.read_commits(&tx, &[key]).unwrap(),
                [target].into_iter().collect()
            );
        }
        HISTORY
            .rewind(&mut tx, u64::MAX, u64::MAX, |_, _, _| -> Result<()> {
                unreachable!()
            })
            .unwrap();
    }

    #[test]
    fn first_image_must_agree_with_the_commit_set() {
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        HISTORY.record(&mut tx, b"a", 1, None).unwrap();
        HISTORY.record(&mut tx, b"a", 2, Some(b"x")).unwrap();
        tx.delete(HISTORY.changeset, &changeset_key(1, b"a"))
            .unwrap();
        let check =
            |tx: &mut _| HISTORY.rewind(tx, 0, 2, |_, _, _| -> Result<()> { unreachable!() });
        assert!(matches!(
            check(&mut tx),
            Err(HistoryError::MissingPreimage { commit: 1, .. })
        ));
        tx.put(HISTORY.history, b"a", b"bad").unwrap();
        assert!(matches!(
            check(&mut tx),
            Err(HistoryError::InvalidCommits { .. })
        ));
        tx.delete(HISTORY.history, b"a").unwrap();
        assert!(matches!(
            check(&mut tx),
            Err(HistoryError::MissingCommit { commit: 2, .. })
        ));
    }

    #[test]
    fn restore_error_aborts_across_batches() {
        let db = MemoryStore::new();
        let mut tx = db.begin_write().unwrap();
        for key in [b"a", b"b"] {
            HISTORY.record(&mut tx, key, 1, Some(b"old")).unwrap();
        }
        tx.commit().unwrap();
        let live = Table("Live");
        let mut tx = db.begin_write().unwrap();
        let result = HISTORY.replay(
            &mut tx,
            0,
            1,
            Limits { rows: 1, bytes: 64 },
            |tx, key, value| {
                if key == b"b" {
                    assert!(
                        tx.get(HISTORY.changeset, &changeset_key(1, b"a"))
                            .unwrap()
                            .is_none()
                    );
                    return Err(HistoryError::Storage(golemdb_storage::StorageError::Full));
                }
                tx.put(live, key, value.unwrap())?;
                Ok(())
            },
        );
        assert!(matches!(
            result,
            Err(HistoryError::Storage(golemdb_storage::StorageError::Full))
        ));
        tx.abort();
        let tx = db.begin_read().unwrap();
        for key in [b"a", b"b"] {
            assert_eq!(tx.get(live, key).unwrap(), None);
            assert_eq!(HISTORY.read_commits(&tx, key).unwrap().latest(), Some(1));
            assert_eq!(
                tx.get(HISTORY.changeset, &changeset_key(1, key)).unwrap(),
                Some(b"old".to_vec())
            );
        }
    }
}
