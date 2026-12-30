use std::{
    collections::BTreeMap,
    ops::{Range, RangeInclusive},
};

use crate::{CommitId, ImmutableDataOrdinal};

/// What a database can still read. Every commit range ends at the same head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retention {
    /// Commits whose state `get` can read.
    pub state: RangeInclusive<CommitId>,
    /// Every declared immutable-data segment, by name.
    pub segments: BTreeMap<String, RetainedSegment>,
}

/// What can still be read of an immutable-data segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedSegment {
    /// Commits whose rows can be read.
    pub commits: RangeInclusive<CommitId>,
    /// Ordinals that can be read; empty when no row is left.
    pub ordinals: Range<ImmutableDataOrdinal>,
}

/// Public seal result. The commit ID is provisional until successful commit;
/// internal cell/index diffs and buffered storage rows are not exposed here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealInfo {
    pub commit_id: CommitId,
    pub state_root: [u8; 32],
    pub index_root: [u8; 32],
}

impl From<&golemdb_branch::SealedCommit> for SealInfo {
    fn from(sealed: &golemdb_branch::SealedCommit) -> Self {
        Self {
            commit_id: sealed.commit_id,
            state_root: sealed.state_root,
            index_root: sealed.index_root,
        }
    }
}
