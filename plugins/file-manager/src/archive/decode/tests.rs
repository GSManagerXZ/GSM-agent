use super::*;
use std::io::Cursor;

const NAME: &str = "地图/file.txt";
const DATA: &[u8] = b"archive payload";

fn check(format: Format, bytes: Vec<u8>, expected_name: &str) {
    let mut output = Vec::new();
    decode(Cursor::new(bytes), format, &mut output).unwrap();
    let mut input = output.as_slice();
    let n = len_read(&mut input).unwrap();
    let Event::Entry(record) = serde_json::from_slice(&input[..n]).unwrap() else {
        panic!()
    };
    assert_eq!(record.path, expected_name);
    assert!(!record.directory);
    input = &input[n..];
    let n = len_read(&mut input).unwrap();
    assert_eq!(&input[..n], DATA);
    assert_eq!(&input[n..], &[0; 4]);
}

fn archive_tar() -> Vec<u8> {
    let mut builder = ::tar::Builder::new(Vec::new());
    let mut header = ::tar::Header::new_gnu();
    header.set_size(DATA.len() as u64);
    header.set_mode(0o644);
    builder.append_data(&mut header, NAME, DATA).unwrap();
    builder.into_inner().unwrap()
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gzip.write_all(data).unwrap();
    gzip.finish().unwrap()
}

fn zip(names: &[&str]) -> Vec<u8> {
    let mut zip = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
    for name in names {
        zip.start_file(
            *name,
            ::zip::write::SimpleFileOptions::default()
                .compression_method(::zip::CompressionMethod::Deflated),
        )
        .unwrap();
        zip.write_all(DATA).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[test]
fn supported_codecs_preserve_bytes_and_names() {
    let tar = archive_tar();
    check(Format::Tar, tar.clone(), NAME);
    check(Format::TarGz, gzip(&tar), NAME);
    check(Format::Gz, gzip(DATA), "data");
    let mut bz = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    bz.write_all(&tar).unwrap();
    check(Format::TarBz2, bz.finish().unwrap(), NAME);
    let mut xz = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::default()).unwrap();
    xz.write_all(&tar).unwrap();
    check(Format::TarXz, xz.finish().unwrap(), NAME);
    check(Format::Zip, zip(&[NAME]), NAME);
    let mut seven = sevenz_rust2::ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    seven.set_encrypt_header(false);
    seven
        .push_archive_entry(sevenz_rust2::ArchiveEntry::new_file(NAME), Some(DATA))
        .unwrap();
    check(Format::Seven, seven.finish().unwrap().into_inner(), NAME);
}

#[test]
fn single_volume_rar_verifies_stored_payload() {
    fn crc(data: &[u8]) -> u32 {
        let mut crc = flate2::Crc::new();
        crc.update(data);
        crc.sum()
    }
    fn header(out: &mut Vec<u8>, id: u8, flags: u16, body: &[u8]) {
        let mut checked = vec![id];
        checked.extend(flags.to_le_bytes());
        checked.extend(((body.len() + 7) as u16).to_le_bytes());
        checked.extend(body);
        out.extend((crc(&checked) as u16).to_le_bytes());
        out.extend(checked);
    }
    let mut bytes = b"Rar!\x1a\x07\x00".to_vec();
    header(&mut bytes, 0x73, 0, &[0; 6]);
    let name = b"folder/file.txt";
    let mut fields = Vec::new();
    fields.extend((DATA.len() as u32).to_le_bytes());
    fields.extend((DATA.len() as u32).to_le_bytes());
    fields.push(3); // Unix
    fields.extend(crc(DATA).to_le_bytes());
    fields.extend([0; 4]);
    fields.extend([29, 0x30]);
    fields.extend((name.len() as u16).to_le_bytes());
    fields.extend(0o100644u32.to_le_bytes());
    fields.extend(name);
    header(&mut bytes, 0x74, 0x8000, &fields);
    let data_start = bytes.len();
    bytes.extend(DATA);
    header(&mut bytes, 0x7b, 0, &[]);
    check(Format::Rar, bytes.clone(), "folder/file.txt");
    bytes[data_start] ^= 1;
    assert!(decode(Cursor::new(bytes), Format::Rar, &mut Vec::new()).is_err());
}

#[test]
fn malformed_footer_and_duplicate_zip_are_rejected() {
    let mut cloaked = zip(&["aaa"]);
    cloaked[30..33].copy_from_slice(b"bbb");
    assert!(super::zip(Cursor::new(&cloaked), Records::new(io::sink()), true).is_err());
    assert!(decode(Cursor::new(cloaked), Format::Zip, &mut Vec::new()).is_err());

    let mut bytes = zip(&["aaa", "bbb"]);
    let entries: Vec<_> = bytes
        .windows(4)
        .enumerate()
        .filter_map(|(i, v)| (v == b"PK\x01\x02").then_some(i))
        .collect();
    assert_eq!(entries.len(), 2);
    bytes[entries[1] + 46..entries[1] + 49].copy_from_slice(b"aaa");
    assert!(super::zip(Cursor::new(&bytes), Records::new(io::sink()), true).is_err());
    assert!(decode(Cursor::new(bytes), Format::Zip, &mut Vec::new()).is_err());
    let mut tar = archive_tar();
    tar.truncate(tar.len() - 512);
    assert!(decode(Cursor::new(tar), Format::Tar, &mut Vec::new()).is_err());
    let mut gz = gzip(DATA);
    gz.truncate(gz.len() - 4);
    assert!(decode(Cursor::new(gz), Format::Gz, &mut Vec::new()).is_err());
    let concatenate = [gzip(DATA), gzip(DATA)].concat();
    assert!(decode(Cursor::new(concatenate), Format::Gz, &mut Vec::new()).is_err());
}

#[test]
fn zip_preview_keeps_the_entry_budget_without_body_frames() {
    let bytes = zip(&[NAME, "empty.txt"]);
    let mut out = Vec::new();
    super::zip(Cursor::new(&bytes), Records::new(&mut out), true).unwrap();
    let mut rest = out.as_slice();
    for name in [NAME, "empty.txt"] {
        let len = len_read(&mut rest).unwrap();
        let Event::Entry(record) = serde_json::from_slice(&rest[..len]).unwrap() else {
            panic!()
        };
        assert_eq!(record.path, name);
        assert_eq!(record.len, Some(DATA.len() as u64));
        rest = &rest[len..];
    }
    assert!(rest.is_empty());
    let mut records = Records::new(io::sink());
    records.total = MAX_BYTES - DATA.len() as u64;
    assert!(super::zip(Cursor::new(&bytes), records, true).is_err());
}
