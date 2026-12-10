use golemdb_api::{FORMAT, ROARING};
use golemdb_merkle::HashAlgorithm;
use golemdb_storage::{ReadTransaction, StorageError, Store, Table};

const SUPERBLOCK: Table = Table("Superblock");

/// Why a store's `Superblock` is refused.
#[derive(Debug, thiserror::Error)]
pub enum SuperblockError {
    /// The store's `format` is missing or not the one this build reads.
    #[error("the store's format is not {FORMAT}: {0:?}")]
    Format(Option<Vec<u8>>),
    /// The store's `roaring` is missing or not the one this build reads.
    #[error("the store's container codec is not {ROARING}: {0:?}")]
    Roaring(Option<Vec<u8>>),
    /// The store's `hash_fn` is missing or unknown.
    #[error("the store has no valid hash function: {0:?}")]
    HashFunction(Option<Vec<u8>>),
}

/// The hash algorithm of a store in this build's format.
pub(crate) fn hash_algorithm<E>(store: &impl Store) -> Result<HashAlgorithm, E>
where
    E: From<StorageError> + From<SuperblockError>,
{
    let read = store.begin_read()?;
    let format = read.get(SUPERBLOCK, b"format")?;
    if format.as_deref() != Some(&FORMAT.to_be_bytes()[..]) {
        return Err(SuperblockError::Format(format).into());
    }
    let roaring = read.get(SUPERBLOCK, b"roaring")?;
    if roaring.as_deref() != Some(&ROARING.to_be_bytes()[..]) {
        return Err(SuperblockError::Roaring(roaring).into());
    }
    let hash_fn = read.get(SUPERBLOCK, b"hash_fn")?;
    (hash_fn.as_deref())
        .and_then(|id| id.try_into().ok())
        .and_then(|id| HashAlgorithm::from_id(u16::from_be_bytes(id)))
        .ok_or(SuperblockError::HashFunction(hash_fn).into())
}
