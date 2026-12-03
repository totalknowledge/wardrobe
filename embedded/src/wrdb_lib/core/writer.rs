use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

use super::storage_format::{BsonBinaryFormat, NativeBinaryIndexFormat};

const PADDING_BUFFER_SIZE: usize = 512;

pub struct DatabaseWriter {
    file_handle: File,
}

impl DatabaseWriter {
    pub fn open_drawer<P: AsRef<Path>>(file_path: P) -> std::io::Result<Self> {
        Self::open_drawer_with_access_mode(file_path, crate::AccessMode::ReadWrite)
    }

    pub(crate) fn open_drawer_with_access_mode(
        file_path: impl AsRef<Path>,
        access_mode: crate::AccessMode,
    ) -> std::io::Result<Self> {
        let path = file_path.as_ref();
        let file_handle = match access_mode {
            crate::AccessMode::ReadOnly => File::open(path).map_err(|error| {
                std::io::Error::new(
                    error.kind(),
                    format!(
                        "Cannot open required drawer file {}: {error}",
                        path.display()
                    ),
                )
            })?,
            crate::AccessMode::ReadWrite => OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(path)?,
        };

        Ok(Self { file_handle })
    }

    pub fn current_length(&self) -> std::io::Result<u64> {
        Ok(self.file_handle.metadata()?.len())
    }

    pub fn rewrite_all(&mut self, contents: &[u8]) -> std::io::Result<()> {
        self.file_handle.set_len(0)?;
        self.file_handle.seek(SeekFrom::Start(0))?;
        self.file_handle.write_all(contents)?;

        Ok(())
    }

    pub(crate) fn file_handle_mut(&mut self) -> &mut File {
        &mut self.file_handle
    }

    pub fn append_record(
        &mut self,
        record_payload: &[u8],
        alignment_chunk_size: usize,
    ) -> std::io::Result<u64> {
        let starting_offset = self.file_handle.seek(SeekFrom::End(0))?;

        self.write_aligned_payload(record_payload, alignment_chunk_size)?;

        Ok(starting_offset)
    }

    pub fn append_aligned_index(
        &mut self,
        index_payload: &[u8],
        alignment_chunk_size: usize,
    ) -> std::io::Result<u64> {
        let starting_offset = self.file_handle.seek(SeekFrom::End(0))?;

        self.write_aligned_payload(index_payload, alignment_chunk_size)?;

        Ok(starting_offset)
    }

    pub fn overwrite_at_offset(
        &mut self,
        byte_offset: u64,
        replacement_payload: &[u8],
        alignment_chunk_size: usize,
    ) -> std::io::Result<()> {
        self.file_handle.seek(SeekFrom::Start(byte_offset))?;

        self.write_aligned_payload(replacement_payload, alignment_chunk_size)
    }

    pub fn write_tombstone_at_offset(
        &mut self,
        byte_offset: u64,
        alignment_chunk_size: usize,
    ) -> std::io::Result<()> {
        if alignment_chunk_size < BsonBinaryFormat::frame_header_len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Alignment chunk size is too small for BSON tombstone frame",
            ));
        }

        self.file_handle.seek(SeekFrom::Start(byte_offset))?;

        let tombstone_frame = BsonBinaryFormat::tombstone_frame(alignment_chunk_size)?;
        let remaining_padding = alignment_chunk_size - tombstone_frame.len();
        self.file_handle.write_all(&tombstone_frame)?;
        self.write_padding(remaining_padding)?;

        Ok(())
    }

    fn write_aligned_payload(
        &mut self,
        payload: &[u8],
        alignment_chunk_size: usize,
    ) -> std::io::Result<()> {
        if alignment_chunk_size == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Alignment chunk size must be greater than zero",
            ));
        }

        let slot_size = if alignment_chunk_size < payload.len() {
            let remainder = payload.len() % alignment_chunk_size;
            if remainder == 0 {
                payload.len()
            } else {
                payload.len() + (alignment_chunk_size - remainder)
            }
        } else {
            alignment_chunk_size
        };

        let processed_payload = if BsonBinaryFormat::is_binary_frame(payload) {
            BsonBinaryFormat::with_slot_size(payload, slot_size)?
        } else if NativeBinaryIndexFormat::is_binary_frame(payload) {
            NativeBinaryIndexFormat::with_slot_size(payload, slot_size)?
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "WRDB or WIDX binary frame expected; legacy text storage is no longer supported",
            ));
        };

        let padding_needed = slot_size - processed_payload.len();
        self.file_handle.write_all(&processed_payload)?;
        self.write_padding(padding_needed)?;
        Ok(())
    }

    fn write_padding(&mut self, padding_needed: usize) -> std::io::Result<()> {
        let mut padding_needed = padding_needed;
        let padding_buffer = [0u8; PADDING_BUFFER_SIZE];

        while padding_needed > 0 {
            let chunk_size = padding_needed.min(padding_buffer.len());
            self.file_handle.write_all(&padding_buffer[..chunk_size])?;
            padding_needed -= chunk_size;
        }

        Ok(())
    }
}
