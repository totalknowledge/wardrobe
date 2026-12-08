use std::io::Result;
use std::path::{Path, PathBuf};

use super::validation as catalog_validation;

pub use wardrobe_client::{StorageCoordinate, StorageInventory, StorageLocator, StorageScope};

pub(crate) fn validate_coordinate(coordinate: &StorageCoordinate) -> Result<()> {
    catalog_validation::validate_storage_coordinate_component("tenant", coordinate.tenant())?;
    catalog_validation::validate_storage_coordinate_component("wardrobe", coordinate.wardrobe())?;
    catalog_validation::validate_storage_coordinate_component("bay", coordinate.bay())
}

pub(crate) fn coordinate_path_under(
    coordinate: &StorageCoordinate,
    root_directory: &Path,
) -> PathBuf {
    root_directory
        .join(coordinate.tenant())
        .join(coordinate.wardrobe())
        .join(coordinate.bay())
}

pub(crate) fn validate_scope(scope: &StorageScope) -> Result<()> {
    match scope {
        StorageScope::Tenant { .. } => Ok(()),
        StorageScope::Wardrobe { wardrobe } => {
            catalog_validation::validate_storage_coordinate_component("wardrobe", wardrobe)
        }
        StorageScope::Bay { wardrobe, bay } => {
            catalog_validation::validate_storage_coordinate_component("wardrobe", wardrobe)?;
            catalog_validation::validate_storage_coordinate_component("bay", bay)
        }
        StorageScope::Drawer { namespace } => {
            catalog_validation::validate_storage_coordinate_component("namespace", namespace)
        }
    }
}
