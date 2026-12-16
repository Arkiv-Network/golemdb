use golemdb_branch::{Branches, OperationError};
use golemdb_history::CHANGESET_PREFIX_LEN;
use golemdb_merkle::HashProvider;
use golemdb_metering::{ModelError, PricingProvider};
use golemdb_storage::Store;

use crate::{ApiError, BranchId, Result};

/// Host-funded reserved-cell writes bypass user-record admission and #meta, but
/// retain ordinary branch atomicity, checkpoints, history and commitment handling.
pub(crate) fn set_weight<S: Store, H: HashProvider>(
    branches: &Branches<S, H>,
    provider: &PricingProvider,
    branch: BranchId,
    version: u64,
    name: &str,
    value: u64,
) -> Result<()> {
    let pricing = provider.read()?;
    branches
        .write_with_origin(branch, |origin, writer| {
            pricing.snapshot(origin.get())?;
            let (key, value) =
                pricing
                    .weight_cell(version, name, value)
                    .map_err(|error| match error {
                        ModelError::InvalidConfig(message) => ApiError::invalid_argument(message),
                        error => error.into(),
                    })?;
            let store = branches.store();
            if key
                .encode()
                .len()
                .checked_add(CHANGESET_PREFIX_LEN)
                .is_none_or(|len| len > store.max_key_size())
                || value.encoded_bytes().len() > store.max_value_size()
            {
                return Err(ApiError::invalid_argument(
                    "metering cell or its changeset exceeds backend key/value limits",
                ));
            }
            writer.put(key, value);
            Ok(())
        })
        .map_err(|error| match error {
            OperationError::Branch(error) => error.into(),
            OperationError::Operation(error) => error,
        })
}
