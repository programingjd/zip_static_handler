//! Builds small zip archives for the tests.

pub(crate) fn zip(files: &[(&str, &[u8])]) -> Vec<u8> {
    zip_with_method(files, false)
}

pub(crate) fn zip_with_method(files: &[(&str, &[u8])], deflate: bool) -> Vec<u8> {
    let mut zip = vec![];
    let mut directory = vec![];
    for (name, content) in files {
        let len = content.len() as u32;
        let mut data = vec![];
        if deflate {
            // One final block, that isn't compressed
            data.push(1);
            data.extend((len as u16).to_le_bytes());
            data.extend((!len as u16).to_le_bytes());
        }
        data.extend_from_slice(content);
        // Version, flags (utf-8 names), compression method, time, date
        let mut header = vec![20, 0, 0, 8, if deflate { 8 } else { 0 }, 0, 0, 0, 0, 0];
        header.extend(crc32fast::hash(content).to_le_bytes());
        header.extend((data.len() as u32).to_le_bytes());
        header.extend(len.to_le_bytes());
        header.extend((name.len() as u16).to_le_bytes());
        header.extend([0, 0]);
        directory.extend(b"PK\x01\x02\x14\x00");
        directory.extend_from_slice(&header);
        // Comment length, disk number, attributes
        directory.extend([0; 10]);
        directory.extend((zip.len() as u32).to_le_bytes());
        directory.extend(name.as_bytes());
        zip.extend(b"PK\x03\x04");
        zip.extend(header);
        zip.extend(name.as_bytes());
        zip.extend(data);
    }
    let count = (files.len() as u16).to_le_bytes();
    let start = zip.len() as u32;
    zip.extend_from_slice(&directory);
    zip.extend(b"PK\x05\x06\0\0\0\0");
    zip.extend(count);
    zip.extend(count);
    zip.extend((directory.len() as u32).to_le_bytes());
    zip.extend(start.to_le_bytes());
    zip.extend([0, 0]);
    zip
}
