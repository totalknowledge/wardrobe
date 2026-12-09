use std::io::Result;
use std::path::{Path, PathBuf};

use super::validation as catalog_validation;

pub use wardrobe_client::{StorageCoordinate, StorageInventory, StorageLocator, StorageScope};

pub(crate) fn validate_coordinate(coordinate: &StorageCoordinate) -> Result<()> {
    catalog_validation::validate_storage_coordinate_component("tenant", coordinate.tenant())?;
    catalog_validation::validate_storage_coordinate_component("wardrobe", coordinate.wardrobe())?;
    catalog_validation::validate_optional_storage_bay(coordinate.bay())
}

pub(crate) fn coordinate_path_under(
    coordinate: &StorageCoordinate,
    root_directory: &Path,
) -> PathBuf {
    catalog_validation::schema_storage_path(
        &root_directory
            .join(coordinate.tenant())
            .join(coordinate.wardrobe()),
        coordinate.bay(),
    )
}

pub(crate) fn validate_scope(scope: &StorageScope) -> Result<()> {
    match scope {
        StorageScope::Tenant { .. } => Ok(()),
        StorageScope::Wardrobe { wardrobe } => {
            catalog_validation::validate_storage_coordinate_component("wardrobe", wardrobe)
        }
        StorageScope::Bay { wardrobe, bay } => {
            catalog_validation::validate_storage_coordinate_component("wardrobe", wardrobe)?;
            catalog_validation::validate_optional_storage_bay(bay)
        }
        StorageScope::Drawer { namespace } => {
            catalog_validation::validate_storage_coordinate_component("namespace", namespace)
        }
    }
}
