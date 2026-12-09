use std::io::Result;
use std::path::{Path, PathBuf};

use super::storage::{
    StorageCoordinate, StorageScope, coordinate_path_under, validate_coordinate,
    validate_scope as validate_storage_scope,
};
use super::validation as catalog_validation;
use crate::wrdb_lib::pointer;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DatabaseRoute {
    Coordinate(StorageCoordinate),
    Database(String),
    Schema { database: String, schema: String },
}

impl DatabaseRoute {
    /// Routes a wardrobe/bay pair. Without a bay, drawers live directly in the
    /// wardrobe directory, so the route is the wardrobe route itself; this keeps a
    /// single database handle per storage directory.
    pub(crate) fn schema(database: String, schema: String) -> Self {
        if catalog_validation::is_absent_bay(&schema) {
            Self::Database(database)
        } else {
            Self::Schema { database, schema }
        }
    }

    pub(crate) fn storage_path(&self, root_directory: &Path) -> Result<PathBuf> {
        match self {
            Self::Coordinate(coordinate) => {
                validate_coordinate(coordinate)?;
                Ok(coordinate_path_under(coordinate, root_directory))
            }
            Self::Database(database) => {
                catalog_validation::validate_storage_coordinate_component("wardrobe", database)?;
                Ok(root_directory.join(database))
            }
            Self::Schema { database, schema } => {
                catalog_validation::validate_storage_coordinate_component("wardrobe", database)?;
                catalog_validation::validate_storage_coordinate_component("bay", schema)?;
                Ok(root_directory.join(database).join(schema))
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ExecutionContext<'a> {
    pub(crate) drawer_namespace: Option<&'a str>,
}

impl ExecutionContext<'_> {
    pub(crate) fn root() -> Self {
        Self {
            drawer_namespace: None,
        }
    }
}

pub(crate) fn validate_scope(scope: &StorageScope) -> Result<()> {
    validate_storage_scope(scope)
}

pub(crate) fn coordinate_catalog_database(coordinate: &StorageCoordinate) -> String {
    format!("{}/{}", coordinate.tenant(), coordinate.wardrobe())
}

pub(crate) fn coordinate_database_path(
    root_directory: &Path,
    coordinate: &StorageCoordinate,
) -> Result<PathBuf> {
    DatabaseRoute::Coordinate(coordinate.clone()).storage_path(root_directory)
}

pub(crate) fn database_scope_path(root_directory: &Path, database: &str) -> Result<PathBuf> {
    catalog_validation::database_path_from_name(root_directory, database)
}

pub(crate) fn schema_scope_path(
    root_directory: &Path,
    database: &str,
    schema: &str,
) -> Result<PathBuf> {
    if catalog_validation::is_absent_bay(schema) {
        return catalog_validation::database_path_from_name(root_directory, database);
    }
    catalog_validation::database_path_from_name(root_directory, &format!("{database}/{schema}"))
}

pub(crate) fn tenant_schema_path(route_path: &Path, schema: &str) -> PathBuf {
    catalog_validation::schema_storage_path(route_path, schema)
}

pub(crate) fn scoped_drawer_name(drawer_name: &str, drawer_namespace: Option<&str>) -> String {
    pointer::scoped_drawer_name(drawer_name, drawer_namespace)
}

pub(crate) fn scoped_pointer(pointer: &str, drawer_namespace: Option<&str>) -> String {
    pointer::scoped_pointer(pointer, drawer_namespace)
}
