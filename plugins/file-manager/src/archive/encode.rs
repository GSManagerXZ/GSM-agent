use super::{Format, archive_error, limits::Scratch};
use crate::{
    management::fs_error,
    tree::{self, Node},
};
use gsm_file_access::{Access, EntryKind};
use gsm_plugin_sdk::CallError;
use std::io::{self, Read, Write};

pub fn write(
    scratch: &mut Scratch,
    format: Format,
    access: &Access,
    generation: &str,
    nodes: &[Node],
) -> Result<(), CallError> {
    match format {
        Format::Tar => write_tar(scratch, access, generation, nodes).map(|_| ()),
        Format::TarGz => {
            let out = flate2::write::GzEncoder::new(scratch, flate2::Compression::default());
            write_tar(out, access, generation, nodes)?
                .finish()
                .map_err(fs_error)?;
            Ok(())
        }
        Format::Zip => {
            let mut writer = zip::ZipWriter::new(scratch);
            for node in nodes {
                let name = &node.relative;
                if node.entry.kind == EntryKind::Directory {
                    writer
                        .add_directory(name, zip::write::SimpleFileOptions::default())
                        .map_err(zip_error)?;
                } else {
                    let opts = zip::write::SimpleFileOptions::default()
                        .compression_method(zip::CompressionMethod::Deflated)
                        .large_file(node.entry.size >= u32::MAX as u64 - (32 << 20));
                    writer.start_file(name, opts).map_err(zip_error)?;
                    tree::copy_exact(
                        tree::open(access, generation, node)?,
                        &mut writer,
                        node.entry.size,
                    )?;
                }
            }
            writer.finish().map_err(zip_error)?;
            Ok(())
        }
        Format::Seven => {
            let mut writer = sevenz_rust2::ArchiveWriter::new(scratch).map_err(archive_error)?;
            writer.set_encrypt_header(false);
            for node in nodes {
                if node.entry.kind == EntryKind::Directory {
                    writer
                        .push_archive_entry::<io::Empty>(
                            sevenz_rust2::ArchiveEntry::new_directory(&node.relative),
                            None,
                        )
                        .map_err(archive_error)?;
                } else {
                    let input = tree::open(access, generation, node)?;
                    let count = writer
                        .push_archive_entry(
                            sevenz_rust2::ArchiveEntry::new_file(&node.relative),
                            Some(input.take(node.entry.size + 1)),
                        )
                        .map_err(archive_error)?
                        .size;
                    if count != node.entry.size {
                        return Err(CallError::invalid("文件内容长度在压缩期间发生变化"));
                    }
                }
            }
            writer.finish().map_err(fs_error)?;
            Ok(())
        }
        _ => Err(CallError::invalid("该归档格式仅支持解压")),
    }
}

fn zip_error(error: zip::result::ZipError) -> CallError {
    match error {
        zip::result::ZipError::Io(error) => fs_error(error),
        other => archive_error(other),
    }
}

fn write_tar<W: Write>(
    out: W,
    access: &Access,
    generation: &str,
    nodes: &[Node],
) -> Result<W, CallError> {
    let mut writer = tar::Builder::new(out);
    for node in nodes {
        let mut header = tar::Header::new_gnu();
        let directory = node.entry.kind == EntryKind::Directory;
        header.set_entry_type(if directory {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        header.set_size(if directory { 0 } else { node.entry.size });
        header.set_mode(if directory { 0o755 } else { 0o644 });
        if directory {
            writer
                .append_data(&mut header, &node.relative, io::empty())
                .map_err(fs_error)?;
        } else {
            let mut input = tree::open(access, generation, node)?;
            let mut bounded = (&mut input).take(node.entry.size);
            writer
                .append_data(&mut header, &node.relative, &mut bounded)
                .map_err(fs_error)?;
            if bounded.limit() != 0 || input.read(&mut [0]).map_err(fs_error)? != 0 {
                return Err(CallError::invalid("文件内容长度在归档期间发生变化"));
            }
        }
    }
    writer.into_inner().map_err(fs_error)
}
