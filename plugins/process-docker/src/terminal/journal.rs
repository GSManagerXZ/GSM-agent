use std::{
    fs::{DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub(super) const CHUNK: usize = 8 * 1024;
pub(super) const WINDOW: u64 = 128;
const SLOT: u64 = CHUNK as u64 + 12;
const BATCH: usize = 32 * 1024;
const META_BYTES: usize = 20;
const MAGIC: &[u8; 4] = b"GTJ1";

#[derive(Clone)]
pub(super) struct Journal(PathBuf);

pub(super) struct Writer {
    journal: Journal,
    ring: File,
    _lock: File,
    meta: Meta,
}

#[derive(Clone, Copy, Default)]
struct Meta {
    last: u64,
    exit: Option<Option<i32>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Record {
    Output(u64, Vec<u8>),
    Gap(u64),
    Exit(Option<i32>),
}

impl Journal {
    pub(super) fn new(root: &Path, instance: Uuid, run: Uuid) -> Self {
        Self(root.join(format!("{instance}-{run}")))
    }

    pub(super) fn purge(&self) -> io::Result<bool> {
        match self.check_directory() {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
        let original = self.0.symlink_metadata()?;
        // 原实例已停止且生命周期锁仍被持有；拒绝清理任何仍由采集者持有的记录。
        let mut files = Vec::new();
        for item in std::fs::read_dir(&self.0)? {
            let name = item?.file_name();
            let name = name
                .to_str()
                .filter(|name| {
                    matches!(
                        *name,
                        "writer.lock" | "live.lock" | "ring" | "pending" | "head"
                    )
                })
                .ok_or_else(|| bad("存在归属不明的终端日志文件，未删除该代次"))?;
            let file = self.open(name, false)?;
            if name.ends_with(".lock") {
                fs2::FileExt::try_lock_exclusive(&file)?;
            }
            files.push((name.to_owned(), file));
        }
        self.metadata()?;
        for (name, file) in files {
            let actual = self.0.symlink_metadata()?;
            if (original.dev(), original.ino()) != (actual.dev(), actual.ino()) {
                return Err(bad("终端日志目录已被替换"));
            }
            let path = self.0.join(name);
            let current = path.symlink_metadata()?;
            let expected = file.metadata()?;
            if (expected.dev(), expected.ino()) != (current.dev(), current.ino())
                || current.nlink() != 1
            {
                return Err(bad("终端日志对象已被替换"));
            }
            std::fs::remove_file(path)?;
        }
        let current = self.0.symlink_metadata()?;
        if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
            return Err(bad("终端日志目录已被替换"));
        }
        std::fs::remove_dir(&self.0)?;
        File::open(self.0.parent().expect("journal parent"))?.sync_all()?;
        Ok(true)
    }

    pub(super) fn claim(&self) -> io::Result<Option<Writer>> {
        match DirBuilder::new().mode(0o700).create(&self.0) {
            Ok(()) => File::open(self.0.parent().expect("journal parent"))?.sync_all()?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        self.check_directory()?;
        let lock = self.open("writer.lock", true)?;
        match fs2::FileExt::try_lock_exclusive(&lock) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) => return Err(error),
        }
        let meta = self.metadata()?;
        let ring = if meta.last == 0 {
            self.open("ring", true)?
        } else {
            self.open_file("ring", true, false)?
        };
        Ok(Some(Writer {
            journal: self.clone(),
            ring,
            _lock: lock,
            meta,
        }))
    }

    pub(super) fn live(&self) -> io::Result<bool> {
        self.locked("live.lock")
    }

    pub(super) fn writing(&self) -> io::Result<bool> {
        self.locked("writer.lock")
    }

    fn locked(&self, name: &str) -> io::Result<bool> {
        match self.check_directory() {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        }
        let lock = match self.open(name, false) {
            Ok(lock) => lock,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match fs2::FileExt::try_lock_shared(&lock) {
            Ok(()) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(error) => Err(error),
        }
    }

    pub(super) fn publish_live(&self) -> io::Result<File> {
        let lock = self.open("live.lock", true)?;
        fs2::FileExt::lock_exclusive(&lock)?;
        Ok(lock)
    }

    pub(super) fn page(&self, cursor: u64) -> io::Result<Vec<Record>> {
        let meta = match self.check_directory() {
            Ok(()) => self.metadata()?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Meta::default(),
            Err(error) => return Err(error),
        };
        if cursor > meta.last {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "续读游标超出该运行已发布的序号",
            ));
        }
        let mut cursor = cursor;
        let mut records = Vec::new();
        let mut bytes = 0;
        let first = meta.last.saturating_sub(WINDOW - 1).max(1);
        if cursor + 1 < first {
            records.push(Record::Gap(first));
            cursor = first - 1;
        }
        if cursor < meta.last {
            let ring = self.open("ring", false)?;
            let first_read = cursor + 1;
            // 每批既限制字节，也限制记录数量，包含连续的断点标记。
            while cursor < meta.last && records.len() < 32 {
                let seq = cursor + 1;
                let mut header = [0; 12];
                let offset = offset(seq);
                ring.read_exact_at(&mut header, offset)?;
                let seen = u64::from_le_bytes(header[..8].try_into().unwrap());
                if seen != seq {
                    return self.rotated(meta.last);
                }
                let len = u32::from_le_bytes(header[8..].try_into().unwrap()) as usize;
                if len > CHUNK {
                    return Err(bad("终端日志记录超过最大长度"));
                }
                if bytes + len > BATCH {
                    break;
                }
                if len == 0 {
                    records.push(Record::Gap(seq + 1));
                } else {
                    let mut data = vec![0; len];
                    ring.read_exact_at(&mut data, offset + 12)?;
                    records.push(Record::Output(seq, data));
                    bytes += len;
                }
                cursor = seq;
            }
            // 写者继续追加时，整批所触及的槽可能已复用；不要发送可能读到的新代次字节。
            let current = self.metadata()?;
            if current.last >= first_read.saturating_add(WINDOW) {
                return Ok(Vec::new());
            }
        }
        if cursor == meta.last
            && let Some(exit) = meta.exit
        {
            records.push(Record::Exit(exit));
        }
        Ok(records)
    }

    fn rotated(&self, previous: u64) -> io::Result<Vec<Record>> {
        if self.metadata()?.last > previous {
            Ok(Vec::new())
        } else {
            Err(bad("终端日志序号与持久索引不一致"))
        }
    }

    fn metadata(&self) -> io::Result<Meta> {
        let file = match self.open("head", false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Meta::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take((META_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() != META_BYTES || &bytes[..4] != MAGIC {
            return Err(bad("终端日志索引格式无效"));
        }
        let last = u64::from_le_bytes(bytes[4..12].try_into().unwrap());
        let exit = match u32::from_le_bytes(bytes[12..16].try_into().unwrap()) {
            0 => None,
            1 => Some(None),
            2 => Some(Some(i32::from_le_bytes(bytes[16..20].try_into().unwrap()))),
            _ => return Err(bad("终端日志退出状态无效")),
        };
        if last == u64::MAX || (last == 0 && exit.is_some()) {
            return Err(bad("终端日志序号无效"));
        }
        Ok(Meta { last, exit })
    }

    fn check_directory(&self) -> io::Result<()> {
        let meta = self.0.symlink_metadata()?;
        if !meta.is_dir()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o700
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "终端日志目录不属于当前服务或权限不私有",
            ));
        }
        Ok(())
    }

    fn open(&self, name: &str, create: bool) -> io::Result<File> {
        self.open_file(name, create, create)
    }

    fn open_file(&self, name: &str, write: bool, create: bool) -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .write(write)
            .create(create)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.0.join(name))?;
        let meta = file.metadata()?;
        // head 原子替换后，并行读者可能仍持有旧 inode，此时 nlink 为 0。
        if !meta.is_file()
            || meta.uid() != unsafe { libc::geteuid() }
            || meta.mode() & 0o777 != 0o600
            || meta.nlink() > 1
            || (name != "head" && meta.nlink() != 1)
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "终端日志文件不属于当前服务或权限不私有",
            ));
        }
        Ok(file)
    }
}

impl Writer {
    pub(super) fn empty(&self) -> bool {
        self.meta.last == 0
    }

    pub(super) fn sealed(&self) -> bool {
        self.meta.exit.is_some()
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.sealed() || bytes.len() > CHUNK {
            return Err(bad("终端日志已结束或记录过长"));
        }
        let seq = self
            .meta
            .last
            .checked_add(1)
            .filter(|&seq| seq < u64::MAX)
            .ok_or_else(|| bad("终端日志序号耗尽"))?;
        let mut record = Vec::with_capacity(12 + bytes.len());
        record.extend_from_slice(&seq.to_le_bytes());
        record.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        record.extend_from_slice(bytes);
        // 环比可读窗口多一个槽。先同步新槽，再发布 head，未提交的写不覆盖已发布历史。
        self.ring.write_all_at(&record, offset(seq))?;
        self.ring.sync_data()?;
        self.publish(Meta {
            last: seq,
            exit: None,
        })
    }

    pub(super) fn finish(&mut self, code: Option<i32>) -> io::Result<()> {
        if self.sealed() {
            return Ok(());
        }
        self.publish(Meta {
            last: self.meta.last,
            exit: Some(code),
        })
    }

    fn publish(&mut self, meta: Meta) -> io::Result<()> {
        let mut bytes = [0; META_BYTES];
        bytes[..4].copy_from_slice(MAGIC);
        bytes[4..12].copy_from_slice(&meta.last.to_le_bytes());
        let (kind, code): (u32, i32) = match meta.exit {
            None => (0, 0),
            Some(None) => (1, 0),
            Some(Some(code)) => (2, code),
        };
        bytes[12..16].copy_from_slice(&kind.to_le_bytes());
        bytes[16..20].copy_from_slice(&code.to_le_bytes());
        let mut pending = self.journal.open("pending", true)?;
        pending.set_len(0)?;
        pending.write_all(&bytes)?;
        pending.sync_all()?;
        std::fs::rename(self.journal.0.join("pending"), self.journal.0.join("head"))?;
        self.meta = meta;
        File::open(&self.journal.0)?.sync_all()
    }
}

fn offset(seq: u64) -> u64 {
    ((seq - 1) % (WINDOW + 1)) * SLOT
}

fn bad(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Journal) {
        let root = tempfile::tempdir().unwrap();
        let journal = Journal::new(root.path(), Uuid::new_v4(), Uuid::new_v4());
        (root, journal)
    }

    #[test]
    fn one_writer_handoff_preserves_cursor_and_exit_follows_tail() {
        let (_root, journal) = setup();
        assert!(journal.page(0).unwrap().is_empty());
        assert!(journal.page(1).is_err());
        let mut writer = journal.claim().unwrap().unwrap();
        assert!(journal.claim().unwrap().is_none());
        writer.append(&[]).unwrap();
        writer.append(b"one").unwrap();
        drop(writer);
        let mut replacement = journal.claim().unwrap().unwrap();
        replacement.append(&[]).unwrap();
        replacement.append(b"tail").unwrap();
        replacement.finish(Some(17)).unwrap();
        assert_eq!(
            journal.page(0).unwrap(),
            vec![
                Record::Gap(2),
                Record::Output(2, b"one".to_vec()),
                Record::Gap(4),
                Record::Output(4, b"tail".to_vec()),
                Record::Exit(Some(17))
            ]
        );
        assert_eq!(
            journal.page(2).unwrap(),
            vec![
                Record::Gap(4),
                Record::Output(4, b"tail".to_vec()),
                Record::Exit(Some(17))
            ]
        );
        assert_eq!(journal.page(4).unwrap(), vec![Record::Exit(Some(17))]);
        assert!(replacement.append(b"after exit").is_err());
    }

    #[test]
    fn unpublished_slot_cannot_overwrite_readable_history() {
        let (_root, journal) = setup();
        let mut writer = journal.claim().unwrap().unwrap();
        for seq in 1..=WINDOW + 1 {
            writer.append(&[seq as u8]).unwrap();
        }
        let next = WINDOW + 2;
        writer
            .ring
            .write_all_at(&next.to_le_bytes(), offset(next))
            .unwrap();
        writer.ring.sync_data().unwrap();
        drop(writer);
        let first = journal.page(0).unwrap();
        assert_eq!(first[0], Record::Gap(2));
        assert_eq!(first[1], Record::Output(2, vec![2]));
        assert!(journal.page(next).is_err());
        let mut writer = journal.claim().unwrap().unwrap();
        writer.append(b"actual").unwrap();
        assert_eq!(
            journal.page(next - 1).unwrap(),
            vec![Record::Output(next, b"actual".to_vec())]
        );
        assert_eq!(journal.page(0).unwrap()[0], Record::Gap(3));
        assert!(writer.ring.metadata().unwrap().len() <= SLOT * (WINDOW + 1));
    }

    #[test]
    fn data_pages_are_bounded_and_exit_waits_for_last_page() {
        let (_root, journal) = setup();
        let mut writer = journal.claim().unwrap().unwrap();
        for _ in 0..5 {
            writer.append(&[b'x'; CHUNK]).unwrap();
        }
        writer.finish(None).unwrap();
        let mut first = journal.page(0).unwrap();
        assert_eq!(first.len(), 4);
        assert_eq!(first.pop(), Some(Record::Output(4, vec![b'x'; CHUNK])));
        assert_eq!(
            journal.page(4).unwrap(),
            vec![Record::Output(5, vec![b'x'; CHUNK]), Record::Exit(None)]
        );
    }

    #[test]
    fn live_mark_ends_when_capture_holder_drops() {
        let (_root, journal) = setup();
        assert!(!journal.live().unwrap());
        let _writer = journal.claim().unwrap().unwrap();
        let live = journal.publish_live().unwrap();
        assert!(journal.live().unwrap());
        drop(live);
        assert!(!journal.live().unwrap());
    }

    #[test]
    fn refuses_symlink_run_directory_without_touching_target() {
        let (root, journal) = setup();
        std::os::unix::fs::symlink(root.path(), &journal.0).unwrap();
        assert!(journal.claim().is_err());
        assert!(journal.page(0).is_err());
        assert!(!root.path().join("writer.lock").exists());
    }
}
