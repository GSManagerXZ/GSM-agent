use super::{Format, archive_error, limits};
use crate::{
    management::fs_error,
    tree::{MAX_BYTES, MAX_ITEMS, budget},
};
use gsm_plugin_sdk::CallError;
use serde::{Deserialize, Serialize};
use std::{
    fs::File,
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    process::{Child, ChildStdout, Command, Stdio},
};

#[cfg(test)]
mod tests;

const CHUNK: usize = 64 * 1024;
const HEADER: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
pub struct Record {
    pub path: String,
    pub directory: bool,
    pub len: Option<u64>,
}
#[derive(Serialize, Deserialize)]
enum Event {
    Entry(Record),
    Error(String),
}

fn len_read(input: &mut impl Read) -> io::Result<usize> {
    let mut b = [0; 4];
    input.read_exact(&mut b)?;
    Ok(u32::from_be_bytes(b) as usize)
}
fn block(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    out.write_all(&(bytes.len() as u32).to_be_bytes())?;
    out.write_all(bytes)
}

pub struct Decoder {
    child: Child,
    records: RecordReader<ChildStdout>,
    #[cfg(windows)]
    _job: limits::Job,
}
impl Decoder {
    pub fn start(input: File, format: Format, zip_manifest: bool) -> Result<Self, CallError> {
        let mut child = Command::new(std::env::current_exe().map_err(fs_error)?)
            .arg("--decode-archive")
            .arg(format.name())
            .arg(std::process::id().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(input))
            .env_clear()
            .spawn()
            .map_err(fs_error)?;
        #[cfg(windows)]
        let job = match limits::Job::attach(&child) {
            Ok(job) => job,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(fs_error(error));
            }
        };
        let start = if zip_manifest { 2 } else { 1 };
        let signal = child.stdin.take().expect("piped stdin").write_all(&[start]);
        if let Err(error) = signal {
            let _ = child.kill();
            let _ = child.wait();
            return Err(fs_error(error));
        }
        let body = BufReader::new(child.stdout.take().expect("piped stdout"));
        Ok(Self {
            child,
            records: RecordReader { body },
            #[cfg(windows)]
            _job: job,
        })
    }
    pub fn record(&mut self) -> Result<Option<Record>, CallError> {
        self.records.record()
    }
    pub fn body(
        &mut self,
        writer: &mut impl Write,
        total: &mut u64,
        declared: Option<u64>,
    ) -> Result<(), CallError> {
        self.records.body(writer, total, declared)
    }
    pub fn finish(&mut self) -> Result<(), CallError> {
        if self.records.body.read(&mut [0]).map_err(archive_error)? != 0
            || !self.child.wait().map_err(fs_error)?.success()
        {
            return Err(archive_error("解码子进程异常结束"));
        }
        Ok(())
    }
}
pub(crate) struct RecordReader<R> {
    body: BufReader<R>,
}
impl<R: Read> RecordReader<R> {
    pub fn record(&mut self) -> Result<Option<Record>, CallError> {
        let len = len_read(&mut self.body)
            .map_err(|_| archive_error("解码子进程未完整结束（归档损坏或超出内存/CPU 预算）"))?;
        if len == 0 {
            return Ok(None);
        }
        if len > HEADER {
            return Err(budget("归档条目元数据超过预算"));
        }
        let mut data = vec![0; len];
        self.body.read_exact(&mut data).map_err(archive_error)?;
        match serde_json::from_slice::<Event>(&data).map_err(archive_error)? {
            Event::Entry(record) => Ok(Some(record)),
            Event::Error(error) => Err(archive_error(error)),
        }
    }
    pub fn body(
        &mut self,
        writer: &mut impl Write,
        total: &mut u64,
        declared: Option<u64>,
    ) -> Result<(), CallError> {
        if declared.is_some_and(|n| n > MAX_BYTES - *total) {
            return Err(budget("解压输出超过 8 GiB"));
        }
        let mut bytes = 0u64;
        let mut buf = [0; CHUNK];
        loop {
            let n = len_read(&mut self.body).map_err(archive_error)?;
            if n == 0 {
                break;
            }
            if n > CHUNK || n as u64 > MAX_BYTES - *total {
                return Err(budget("解压输出超出预算"));
            }
            bytes += n as u64;
            if declared.is_some_and(|len| bytes > len) {
                return Err(archive_error("条目正文超过声明长度"));
            }
            self.body.read_exact(&mut buf[..n]).map_err(archive_error)?;
            writer.write_all(&buf[..n]).map_err(fs_error)?;
            *total += n as u64;
        }
        if declared.is_some_and(|len| bytes != len) {
            return Err(archive_error("条目正文长度不完整"));
        }
        Ok(())
    }
}
#[cfg(test)]
pub(crate) fn zip_fixture(input: File) -> anyhow::Result<RecordReader<File>> {
    let mut stream = tempfile::tempfile()?;
    decode(input, Format::Zip, &mut stream)?;
    block(&mut stream, &[])?;
    stream.rewind()?;
    Ok(RecordReader {
        body: BufReader::new(stream),
    })
}
impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn run_decoder(format: &str, parent: u32) -> anyhow::Result<()> {
    let input = limits::decoder_input(parent)?;
    let mut start = [0];
    io::stdin().read_exact(&mut start)?;
    let format = Format::parse(format).ok_or_else(|| anyhow::anyhow!("未知解码格式"))?;
    let mut out = BufWriter::new(io::stdout().lock());
    let result = match start {
        [1] => decode(input, format, &mut out),
        [2] if format == Format::Zip => zip(input, Records::new(&mut out), true),
        _ => anyhow::bail!("解码子进程启动确认无效"),
    };
    match result {
        Ok(()) => block(&mut out, &[])?,
        Err(error) => {
            let error: String = error.to_string().chars().take(1024).collect();
            event(&mut out, Event::Error(error))?;
        }
    }
    out.flush()?;
    Ok(())
}

fn event(out: &mut impl Write, event: Event) -> io::Result<()> {
    let value = serde_json::to_vec(&event)?;
    if value.len() > HEADER {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "归档条目元数据过长",
        ));
    }
    block(out, &value)
}
struct Body<'a, W> {
    out: &'a mut W,
    seen: u64,
    max: u64,
}
impl<W: Write> Write for Body<'_, W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(CHUNK);
        if n as u64 > self.max - self.seen {
            return Err(io::Error::new(
                io::ErrorKind::StorageFull,
                "归档解压正文超过预算或声明长度",
            ));
        }
        if n != 0 {
            block(self.out, &data[..n])?;
            self.seen += n as u64;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}
struct Records<W> {
    out: W,
    total: u64,
    count: usize,
}
impl<W: Write> Records<W> {
    fn new(out: W) -> Self {
        Self {
            out,
            total: 0,
            count: 0,
        }
    }
    fn entry(
        &mut self,
        path: &str,
        directory: bool,
        len: Option<u64>,
    ) -> anyhow::Result<Body<'_, W>> {
        self.count += 1;
        anyhow::ensure!(
            self.count <= MAX_ITEMS && path.len() <= 4096,
            "归档元数据超出条目数或路径预算"
        );
        let max = MAX_BYTES - self.total;
        anyhow::ensure!(len.is_none_or(|len| len <= max), "归档解压输出超过 8 GiB");
        event(
            &mut self.out,
            Event::Entry(Record {
                path: path.into(),
                directory,
                len,
            }),
        )?;
        Ok(Body {
            out: &mut self.out,
            seen: 0,
            max: len.unwrap_or(max),
        })
    }
    fn done(&mut self, n: u64, len: Option<u64>) -> anyhow::Result<()> {
        anyhow::ensure!(len.is_none_or(|len| len == n), "档案条目长度与正文不匹配");
        self.total += n;
        block(&mut self.out, &[])?;
        Ok(())
    }
    fn send(
        &mut self,
        path: &str,
        directory: bool,
        len: Option<u64>,
        reader: &mut (impl Read + ?Sized),
    ) -> anyhow::Result<()> {
        anyhow::ensure!(!directory || len == Some(0), "目录条目不应携带文件正文");
        let mut body = self.entry(path, directory, len)?;
        if !directory {
            // 到 EOF 检查 CRC，不可在刚达到声明长度时立即返回。
            let seen = io::copy(reader, &mut body)?;
            self.done(seen, len)?;
        }
        Ok(())
    }
}

fn decode(input: impl Read + Seek, format: Format, output: &mut impl Write) -> anyhow::Result<()> {
    let records = Records::new(output);
    match format {
        Format::Tar => tar(input, records),
        Format::TarGz => tar(flate2::read::MultiGzDecoder::new(input), records),
        Format::TarXz => tar(lzma_rust2::XzReader::new(input, true), records),
        Format::TarBz2 => tar(bzip2::read::MultiBzDecoder::new(input), records),
        Format::Gz => {
            let mut records = records;
            // MultiGzDecoder 验证完整流并拒绝本次只允许单正文的多成员格式。
            let mut gz = flate2::bufread::GzDecoder::new(BufReader::new(input));
            records.send("data", false, None, &mut gz)?;
            let mut input = gz.into_inner();
            anyhow::ensure!(
                input.read(&mut [0])? == 0,
                "单文件 GZ 含第二个成员或多余正文"
            );
            Ok(())
        }
        Format::Zip => zip(input, records, false),
        Format::Seven => seven(input, records),
        Format::Rar => rar(input, records),
    }
}

fn tar(input: impl Read, mut records: Records<impl Write>) -> anyhow::Result<()> {
    const TAR_OVERHEAD: u64 = 64 << 20;
    let limit = MAX_BYTES + TAR_OVERHEAD;
    let mut archive = tar::Archive::new(input.take(limit));
    let mut end = 0u64;
    for file in archive.entries()? {
        let mut file = file?;
        let kind = file.header().entry_type();
        anyhow::ensure!(
            kind.is_file() || kind.is_dir(),
            "TAR 含链接、稀疏文件、设备或特殊文件"
        );
        end = file
            .raw_file_position()
            .checked_add(file.size().min(limit).div_ceil(512) * 512)
            .filter(|offset| *offset < limit)
            .ok_or_else(|| anyhow::anyhow!("TAR 条目偏移超过预算"))?;
        let name = std::str::from_utf8(&file.path_bytes())?.to_owned();
        // tar -C dir . 的根目录元条目不生成输出对象。
        if kind.is_dir() && matches!(name.as_str(), "." | "./") {
            continue;
        }
        let size = file.size();
        records.send(&name, kind.is_dir(), Some(size), &mut file)?;
    }
    // 解压器必须读到物理 EOF，才能核验封装流尾部及长度；非零 TAR 尾随数据拒绝。
    let mut tail = archive.into_inner();
    anyhow::ensure!(limit - tail.limit() == end + 512, "TAR 缺少正常的结束块");
    let mut second_end = [0; 512];
    tail.read_exact(&mut second_end)?;
    anyhow::ensure!(second_end == [0; 512], "TAR 缺少第二个空结束块");
    let mut padding = [0u8; CHUNK];
    loop {
        let n = tail.read(&mut padding)?;
        if n == 0 {
            break;
        }
        anyhow::ensure!(
            padding[..n].iter().all(|v| *v == 0),
            "TAR 结束后存在非零正文"
        );
    }
    anyhow::ensure!(tail.limit() != 0, "TAR 解码量超出预算");
    Ok(())
}

fn zip(
    mut input: impl Read + Seek,
    mut records: Records<impl Write>,
    manifest: bool,
) -> anyhow::Result<()> {
    {
        let mut archive = zip::ZipArchive::new(&mut input)?;
        archive.validate_header_consistency()?;
        anyhow::ensure!(archive.len() <= MAX_ITEMS, "ZIP 条目过多");
        let start = archive.central_directory_start();
        let offsets = (0..archive.len())
            .map(|i| archive.by_index_raw(i).map(|f| f.central_header_start()))
            .collect::<Result<Vec<_>, _>>()?;
        // ZIP 库按解码后的名称建立索引。逐项核对中央目录位置，拒绝被库隐藏的重复条目。
        input.seek(io::SeekFrom::Start(start))?;
        let mut header = [0u8; 46];
        for offset in offsets {
            anyhow::ensure!(
                input.stream_position()? == offset,
                "ZIP 中央目录含重复条目或异常偏移"
            );
            input.read_exact(&mut header)?;
            anyhow::ensure!(header[..4] == *b"PK\x01\x02", "ZIP 中央目录签名无效");
            let tail: i64 = [28, 30, 32]
                .into_iter()
                .map(|i| i64::from(u16::from_le_bytes([header[i], header[i + 1]])))
                .sum();
            input.seek(io::SeekFrom::Current(tail))?;
        }
        let mut next = [0; 4];
        input.read_exact(&mut next)?;
        anyhow::ensure!(next != *b"PK\x01\x02", "ZIP 中央目录含未列出的条目");
    }
    input.rewind()?;
    let mut archive = zip::ZipArchive::new(input)?;
    archive.validate_header_consistency()?;
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let directory = file.is_dir();
        let mode = file.unix_mode().unwrap_or(0) & 0o170000;
        anyhow::ensure!(
            !file.encrypted()
                && matches!(mode, 0 | 0o100000 | 0o040000)
                && !file.is_symlink()
                && !(mode == 0o100000 && directory)
                && !(mode == 0o040000 && !directory),
            "ZIP 含加密、链接、特殊条目或类型矛盾"
        );
        let name = file.name()?.into_owned();
        anyhow::ensure!(
            !name.contains('\u{fffd}') || std::str::from_utf8(file.name_raw()).is_ok(),
            "ZIP 条目名称不能无损解码"
        );
        let size = file.size();
        if manifest {
            // 仍通过 by_index 打开并核对头、类型和预算；正文长度与 CRC 只在执行时验证。
            anyhow::ensure!(!directory || size == 0, "目录条目不应携带文件正文");
            records.entry(&name, directory, Some(size))?;
            records.total += size;
        } else {
            records.send(&name, directory, Some(size), &mut file)?;
        }
    }
    Ok(())
}

fn seven(input: impl Read + Seek, mut records: Records<impl Write>) -> anyhow::Result<()> {
    let mut archive = sevenz_rust2::ArchiveReader::new(input, sevenz_rust2::Password::empty())?;
    archive.set_thread_count(1);
    anyhow::ensure!(archive.archive().files.len() <= MAX_ITEMS, "7z 条目过多");
    let mut result = Ok(());
    let outer = archive.for_each_entries(|entry, data| {
        let attr = entry.windows_attributes;
        let unix_type = (attr >> 16) & 0o170000;
        result = (|| {
            anyhow::ensure!(
                !entry.is_anti_item
                    && attr & 0x400 == 0
                    && matches!(unix_type, 0 | 0o100000 | 0o040000)
                    && !(unix_type == 0o100000 && entry.is_directory)
                    && !(unix_type == 0o040000 && !entry.is_directory),
                "7z 含反条目、链接、设备或类型矛盾：anti={} attrs={attr:#x} dir={}",
                entry.is_anti_item,
                entry.is_directory
            );
            records.send(&entry.name, entry.is_directory, Some(entry.size), data)
        })();
        Ok(result.is_ok())
    });
    result?;
    outer?;
    Ok(())
}

fn rar(input: impl Read + Seek, mut records: Records<impl Write>) -> anyhow::Result<()> {
    let mut limits = rar_reader::Limits::default();
    limits.max_memory = 128 << 20;
    limits.max_entry_size = MAX_BYTES;
    limits.max_total_size = MAX_BYTES;
    limits.max_entries = MAX_ITEMS as u32;
    limits.max_volumes = 1;
    limits.sfx_search = 0;
    let mut archive = rar_reader::Archive::with_limits(input, limits)?;
    anyhow::ensure!(!archive.is_multi_volume(), "RAR 只支持单卷");
    for i in 0..archive.entries().len() {
        let entry = &archive.entries()[i];
        let directory = entry.is_dir();
        let mode = if entry.host_os == rar_reader::HostOs::Unix {
            entry.attributes & 0o170000
        } else {
            0
        };
        anyhow::ensure!(
            !entry.encrypted
                && !entry.is_link()
                && !matches!(entry.name_encoding, rar_reader::NameEncoding::Lossy)
                && matches!(mode, 0 | 0o100000 | 0o040000),
            "RAR 含加密、链接、特殊条目或不可无损解码的文件名"
        );
        let size = entry.size;
        let mut out = records.entry(&entry.name, directory, Some(size))?;
        if !directory {
            let count = archive.extract(i, &mut out)?;
            records.done(count, Some(size))?;
        }
    }
    Ok(())
}
