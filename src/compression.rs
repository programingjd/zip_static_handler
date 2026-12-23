use brotli::enc::BrotliEncoderParams;
use brotli::BrotliDecompress;
use bytes::Bytes;
use crc32fast::Hasher;
use inflate::InflateWriter;
use std::borrow::Cow;
use std::io::{Cursor, Read, Write};
use zip_structs::zip_local_file_header::ZipLocalFileHeader;

/// Returns an error if the content doesn't match the expected crc32.
pub(crate) fn decompress_entry(
    zip_file_header: ZipLocalFileHeader,
    crc32: u32,
) -> crate::errors::Result<Bytes> {
    let content = match zip_file_header.compression_method {
        0u16 /* stored  */ => match zip_file_header.compressed_data {
            Cow::Owned(it) => Bytes::from(it),
            Cow::Borrowed(it) => Bytes::copy_from_slice(it),
        },
        8u16 /* deflate */ => Bytes::from(inflate(
            zip_file_header.compressed_data.as_ref(),
            zip_file_header.uncompressed_size as usize,
        )?),
        _ => return Err("unsupported compression".into()),
    };
    if crc32fast::hash(&content) != crc32 {
        return Err(format!(
            "{} is corrupted (crc32 mismatch)",
            String::from_utf8_lossy(&zip_file_header.file_name_raw)
        )
        .into());
    }
    Ok(content)
}

pub(crate) fn compress_brotli(bytes: &[u8], len: usize) -> Vec<u8> {
    let params = BrotliEncoderParams {
        quality: 11,
        ..Default::default()
    };
    let mut out = Vec::with_capacity(len + 64);
    let mut reader = brotli::CompressorReader::with_params(bytes, 16_384, &params);
    reader.read_to_end(&mut out).expect("failed to compress");
    out
}

pub(crate) fn brotli_decompressed_crc32(bytes: &[u8]) -> Option<u32> {
    let mut cursor = Cursor::new(bytes);
    let mut crc32 = Crc32::default();
    BrotliDecompress(&mut cursor, &mut crc32).ok()?;
    Some(crc32.finalize())
}

fn inflate(bytes: &[u8], len: usize) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    let mut writer = InflateWriter::new(&mut out);
    writer.write_all(bytes)?;
    writer.finish()?;
    Ok(out)
}

#[derive(Default)]
struct Crc32 {
    hasher: Hasher,
}

impl Write for Crc32 {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.hasher.update(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Crc32 {
    fn finalize(self) -> u32 {
        self.hasher.finalize()
    }
}
