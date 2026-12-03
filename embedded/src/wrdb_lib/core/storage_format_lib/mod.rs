pub trait StorageFormat {
    fn serialize_record(value: &DocumentValue) -> std::io::Result<Vec<u8>>;
    fn deserialize_record(bytes: &[u8]) -> std::io::Result<Option<DocumentValue>>;
    fn is_tombstone(bytes: &[u8]) -> bool;
}

mod bson;
mod native_record;
mod native_value;
mod varint;
mod widx;

pub use bson::BsonBinaryFormat;
pub use native_value::{Binary, BinarySubtype, DocumentMap, DocumentValue};
pub(crate) use native_value::{deserialize_native_value, serialize_native_value};
pub use widx::NativeBinaryIndexFormat;
