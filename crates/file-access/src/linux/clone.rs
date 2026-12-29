//! 插件侧的 Linux 目录克隆驱动：分批扫描、流式复制与原子发布。
//! 每次推进的列目录页数/复制字节/条目数有界，使插件能在推进之间回报进度并响应取消。
//! 全部克隆 IPC 走同一个会话：CloneBegin 时执行器已固定源目录句柄并协商
//! 二进制正文，源端扫描、复核与暂存写入复用该会话，不再按路径重开源目录。

use super::{Call, Client, Connection, Reader, Request, Writer, request};
use crate::clone::{
    CloneBeginInfo, CloneKind, CloneNode, ClonePhase, CloneProgress, CloneReceipt, CloneStep,
    MAX_CLONE_DEPTH, MAX_CLONE_PATH, normalize_link, verify_link_chains,
};
use crate::{DirectoryProof, Entry, EntryKind, invalid};
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read as _, Write as _};
use std::time::Duration;

fn invalid_message(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// 扫描页大小；与常规列目录一致，控制单次推进的 IPC 往返。
const SCAN_PAGE: usize = 128;
/// 克隆常规调用的读超时：大页扫描、单文件提交与刷盘不再受 3 秒默认值约束。
const CLONE_TIMEOUT: Duration = Duration::from_secs(60);
/// 克隆发布与整树清理清理可能远慢于常规调用；放宽到有界的 300 秒。
const COMMIT_TIMEOUT: Duration = Duration::from_secs(300);
/// 单次推进最多处理的条目数；小文件与空目录密集的树按步让出，
/// 使插件能在推进之间上报进度并即时响应协作取消。
const STEP_ENTRIES: u64 = 64;

struct DirFrame {
    /// 授权视图内的绝对路径，用于列目录与源端读取。
    path: String,
    /// 相对源目录根的路径，用于构造暂存相对路径与顶层排除匹配。
    rel: String,
    after: Option<String>,
    pending: VecDeque<CloneNode>,
    exhausted: bool,
}

enum Plan {
    Dir {
        rel: String,
        source: String,
        identity: String,
        mode: u32,
    },
    File {
        rel: String,
        source: String,
        size: u64,
        mode: u32,
        identity: String,
    },
    Link {
        rel: String,
        link: String,
    },
}

struct Copying {
    rel: String,
    reader: Reader,
    writer: Writer,
    expected: Entry,
    written: u64,
    eof: bool,
}

pub(crate) struct CloneStage {
    /// 克隆事务唯一会话；CloneBegin 已固定源目录句柄并协商二进制正文。
    conn: Connection,
    exclude: Vec<String>,
    stack: Vec<DirFrame>,
    plan: VecDeque<Plan>,
    /// 待发布符号链接表；扫描完成后整体做链式越界复核。
    links: BTreeMap<String, String>,
    /// 目录按扫描顺序记录；发布前自底向上恢复精确权限。
    dir_modes: Vec<(String, u32)>,
    totals: Option<(u64, u64)>,
    found: u64,
    found_bytes: u64,
    done_entries: u64,
    done_bytes: u64,
    copying: Option<Copying>,
    modes_restored: bool,
    live: bool,
}

impl CloneStage {
    pub(crate) fn begin(
        client: &Client,
        request: &crate::clone::CloneRequest<'_>,
    ) -> io::Result<Self> {
        let exclude = crate::clone::validated_excludes(request.exclude_top_level)?;
        let conn = client.connect(Some(request.generation))?;
        Self::assemble(
            conn,
            request.source,
            request.target,
            request.expected_source,
            exclude,
        )
    }

    /// 组装克隆事务；测试用内存流会话替代真实执行器连接。
    fn assemble(
        stage_conn: Connection,
        source: &str,
        target: &str,
        expected_source: Option<&crate::DirectoryProof>,
        exclude: Vec<String>,
    ) -> io::Result<Self> {
        let mut conn = stage_conn;
        // B5：CloneBegin 的执行器回执可能超过 3 秒默认超时；必须在开流前
        // 放宽克隆会话的初始读写超时，并在克隆过程中保持合适的有界超时。
        conn.set_timeouts(CLONE_TIMEOUT)?;
        conn.open::<CloneBeginInfo>(Request::CloneBegin {
            source: source.into(),
            target: target.into(),
            expected: expected_source.cloned(),
        })?;
        let source = source.to_string();
        Ok(Self {
            conn,
            stack: vec![DirFrame {
                path: source,
                rel: String::new(),
                after: None,
                pending: VecDeque::new(),
                exhausted: false,
            }],
            exclude,
            links: BTreeMap::new(),
            plan: VecDeque::new(),
            dir_modes: Vec::new(),
            totals: None,
            found: 0,
            found_bytes: 0,
            done_entries: 0,
            done_bytes: 0,
            copying: None,
            modes_restored: false,
            live: true,
        })
    }

    pub(crate) fn advance(&mut self, pages: usize, bytes: u64) -> io::Result<CloneStep> {
        if !self.live {
            return Err(invalid("克隆事务已结束"));
        }
        if self.totals.is_none() && !self.scan(pages)? {
            return Ok(CloneStep::Continue(CloneProgress {
                phase: ClonePhase::Scanning,
                copied_entries: self.found,
                total_entries: None,
                copied_bytes: 0,
                total_bytes: None,
            }));
        }
        if self.totals.is_none() {
            // 扫描完成后对待发布符号链接做整体链式展开复核（B4）。
            verify_link_chains(&self.links, false)?;
            self.totals = Some((self.found, self.found_bytes));
        }
        let (total_entries, total_bytes) = self.totals.unwrap();
        if self.copying.is_some() || !self.plan.is_empty() {
            self.copy(bytes)?;
            return Ok(CloneStep::Continue(CloneProgress {
                phase: ClonePhase::Copying,
                copied_entries: self.done_entries,
                total_entries: Some(total_entries),
                copied_bytes: self.done_bytes,
                total_bytes: Some(total_bytes),
            }));
        }
        if !self.modes_restored {
            // NIT 2：分步恢复目录权限；每次推进逆序弹出最多 STEP_ENTRIES 项，
            // 数万空目录不会在一次推进内全部串行发完，取消始终即时响应。
            self.restore_modes_step()?;
            self.modes_restored = self.dir_modes.is_empty();
            return Ok(CloneStep::Continue(CloneProgress {
                phase: ClonePhase::Committing,
                copied_entries: self.done_entries,
                total_entries: Some(total_entries),
                copied_bytes: self.done_bytes,
                total_bytes: Some(total_bytes),
            }));
        }
        let proof = self.publish()?;
        self.live = false;
        Ok(CloneStep::Done(CloneReceipt {
            entries: self.done_entries,
            bytes: self.done_bytes,
            excluded_top_level: self.exclude.clone(),
            proof,
        }))
    }

    pub(crate) fn abort(mut self) -> io::Result<()> {
        if !self.live {
            return Err(invalid("克隆事务已结束"));
        }
        if let Some(copying) = self.copying.take() {
            drop(copying.reader);
            // 先终止在途暂存文件，再清空整棵暂存目录。
            copying.writer.abort()?;
        }
        self.live = false;
        // 大树清理同样可能超过 3 秒默认超时，放宽到有界的 300 秒。
        self.conn.set_timeouts(COMMIT_TIMEOUT)?;
        self.conn.call::<()>(Request::Abort, false)
    }

    /// 深度优先扫描；`pages` 只统计列目录往返，本地整理不占预算。
    /// 返回 true 表示整棵源树扫描完毕。
    fn scan(&mut self, mut pages: usize) -> io::Result<bool> {
        while pages > 0 {
            loop {
                let next = match self.stack.last_mut() {
                    None => return Ok(true),
                    Some(frame) => frame
                        .pending
                        .pop_front()
                        .map(|node| (node, frame.path.clone(), frame.rel.clone())),
                };
                let Some((node, parent_path, parent_rel)) = next else {
                    break;
                };
                self.absorb(node, &parent_path, &parent_rel)?;
            }
            let Some(frame) = self.stack.last_mut() else {
                return Ok(true);
            };
            if frame.exhausted {
                self.stack.pop();
                continue;
            }
            let path = frame.path.clone();
            let after = frame.after.clone();
            let page: Vec<CloneNode> = self.conn.call(
                Request::CloneList {
                    exclude_top_level: if frame.rel.is_empty() {
                        self.exclude.clone()
                    } else {
                        Vec::new()
                    },
                    path,
                    after,
                    limit: SCAN_PAGE,
                },
                false,
            )?;
            let frame = self
                .stack
                .last_mut()
                .ok_or_else(|| invalid("扫描状态丢失"))?;
            frame.after = page.last().map(|node| node.name.clone());
            frame.exhausted = page.len() < SCAN_PAGE;
            frame.pending.extend(page);
            pages -= 1;
        }
        Ok(false)
    }

    fn absorb(&mut self, node: CloneNode, parent_path: &str, parent_rel: &str) -> io::Result<()> {
        // 兼容忽略 CloneList 新字段的旧执行器。
        if parent_rel.is_empty() && self.exclude.iter().any(|name| name == &node.name)
            || node.kind == CloneKind::Directory
                && crate::clone::excluded_backup(&node.name, &self.exclude)
        {
            return Ok(());
        }
        let rel = if parent_rel.is_empty() {
            node.name.clone()
        } else {
            format!("{parent_rel}/{}", node.name)
        };
        if rel.split('/').count() > MAX_CLONE_DEPTH || rel.len() > MAX_CLONE_PATH {
            return Err(invalid_message(format!(
                "克隆条目超出深度或路径长度限制：{rel}"
            )));
        }
        let source = format!("{parent_path}/{}", node.name);
        match node.kind {
            CloneKind::Directory => {
                self.dir_modes.push((rel.clone(), node.mode));
                self.plan.push_back(Plan::Dir {
                    rel: rel.clone(),
                    identity: node.identity,
                    mode: node.mode,
                    source: source.clone(),
                });
                self.stack.push(DirFrame {
                    path: source,
                    rel,
                    after: None,
                    pending: VecDeque::new(),
                    exhausted: false,
                });
            }
            CloneKind::Link => {
                let link = node.link.clone().unwrap_or_default();
                normalize_link(parent_rel, &link, false).map_err(|error| {
                    io::Error::new(
                        error.kind(),
                        format!("源目录内符号链接 {rel}（目标 {link:?}）无法克隆：{}", error),
                    )
                })?;
                self.links.insert(rel.clone(), link.clone());
                self.plan.push_back(Plan::Link { rel, link });
            }
            CloneKind::File => {
                self.found_bytes = self
                    .found_bytes
                    .checked_add(node.size)
                    .ok_or_else(|| invalid("克隆文件总大小超出计数范围"))?;
                self.plan.push_back(Plan::File {
                    rel,
                    source,
                    size: node.size,
                    mode: node.mode,
                    identity: node.identity,
                });
            }
        }
        self.found += 1;
        Ok(())
    }

    fn copy(&mut self, mut budget: u64) -> io::Result<()> {
        // 条目预算与字节预算并行：单步最多处理 STEP_ENTRIES 个条目后让出，
        // 大量小文件/空目录也能平滑上报进度并即时响应取消。
        let mut handled = 0u64;
        while budget > 0 && handled < STEP_ENTRIES {
            if let Some(mut copying) = self.copying.take() {
                let used = if copying.eof {
                    0
                } else {
                    self.copy_chunk(&mut copying, budget)?
                };
                budget = budget.saturating_sub(used);
                if copying.eof {
                    let writer = copying.writer;
                    writer.commit()?;
                    let current: Entry = self.conn.call(
                        Request::CloneStat {
                            path: copying.rel.clone(),
                        },
                        false,
                    )?;
                    if current.identity != copying.expected.identity
                        || current.revision != copying.expected.revision
                    {
                        return Err(changed("文件", &copying.rel));
                    }
                    self.done_entries += 1;
                    handled += 1;
                } else {
                    self.copying = Some(copying);
                }
                continue;
            }
            let Some(item) = self.plan.pop_front() else {
                break;
            };
            match item {
                Plan::Dir {
                    rel,
                    identity,
                    mode,
                    source,
                } => {
                    let current: Entry =
                        self.conn.call(Request::CloneStat { path: source }, false)?;
                    if current.identity != identity || current.kind != EntryKind::Directory {
                        return Err(changed("目录", &rel));
                    }
                    self.conn
                        .call::<()>(Request::StageMkdirMode { path: rel, mode }, false)?;
                    self.done_entries += 1;
                    handled += 1;
                    budget -= 1;
                }
                Plan::Link { rel, link } => {
                    self.conn
                        .call::<()>(Request::StageSymlink { path: rel, link }, false)?;
                    self.done_entries += 1;
                    handled += 1;
                    budget -= 1;
                }
                Plan::File {
                    source,
                    size,
                    mode,
                    identity,
                    rel,
                } => {
                    // 二进制正文已在 CloneBegin 协商；源读取与暂存写入复用
                    // 同一克隆会话，执行器相对固定源目录句柄打开文件。
                    let metadata: Entry = open_read_clone(&self.conn, &source)?;
                    let reader = Reader {
                        conn: self.conn.clone(),
                        metadata,
                        pos: 0,
                    };
                    let expected = reader.metadata().clone();
                    if expected.kind != EntryKind::File
                        || expected.identity != identity
                        || expected.size != size
                    {
                        return Err(changed("文件", &rel));
                    }
                    self.conn
                        .call::<()>(Request::StageBeginWriteMode { path: rel, mode }, false)?;
                    self.copying = Some(Copying {
                        rel: source,
                        reader,
                        writer: Writer {
                            conn: self.conn.clone(),
                            done: false,
                        },
                        expected,
                        written: 0,
                        eof: false,
                    });
                    handled += 1;
                    budget -= 1;
                }
            }
        }
        Ok(())
    }

    /// 读取并写入一块内容；返回消耗的预算。读到 EOF 时置位待提交标志。
    fn copy_chunk(&mut self, copying: &mut Copying, budget: u64) -> io::Result<u64> {
        if budget == 0 {
            return Ok(0);
        }
        let want = budget.min(crate::CHUNK_SIZE as u64) as usize;
        let mut buffer = vec![0u8; want];
        let read = copying.reader.read(&mut buffer)?;
        if read == 0 {
            if copying.written != copying.expected.size {
                return Err(invalid_message(format!(
                    "源文件在克隆期间被截断或修改，已中止：{}",
                    copying.rel
                )));
            }
            copying.eof = true;
            return Ok(1);
        }
        buffer.truncate(read);
        copying.writer.write_all(&buffer)?;
        copying.written += read as u64;
        // 每块写入后实时累加进度，10 GiB 级单文件的字节进度不必等 EOF。
        self.done_bytes += read as u64;
        Ok(read as u64)
    }

    /// 自底向上恢复目录的精确权限位；只读目录此时才收紧。
    /// NIT 2：每次调用最多处理 STEP_ENTRIES 项并保留剩余状态到下一次推进。
    fn restore_modes_step(&mut self) -> io::Result<()> {
        for _ in 0..STEP_ENTRIES {
            let Some((rel, mode)) = self.dir_modes.pop() else {
                break;
            };
            self.conn
                .call::<()>(Request::StageChmod { path: rel, mode }, false)?;
        }
        Ok(())
    }

    fn publish(&mut self) -> io::Result<DirectoryProof> {
        // 属主继承的整树遍历可能耗时；临时放宽单帧回执超时。
        self.conn.set_timeouts(COMMIT_TIMEOUT)?;
        // B2：发布前先取暂存目录真实身份；插件用它严格比对目标绑定。
        let proof: DirectoryProof = self.conn.call(Request::StageProof {}, false)?;
        self.conn
            .call::<()>(Request::CommitCloneInheriting {}, true)?;
        Ok(proof)
    }
}

/// 克隆会话内打开源文件：二进制正文协商已在 CloneBegin 完成，
/// 后续 OpenReadClone 复用已协商格式，不再为每个文件新开会话。
fn open_read_clone(conn: &Connection, path: &str) -> io::Result<Entry> {
    let call = Call::scoped(
        &conn.generation,
        Request::OpenReadClone { path: path.into() },
    );
    conn.transaction(false, |stream| request::<Entry>(stream, &call))
}

fn changed(subject: &str, rel: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("源{subject}在克隆期间发生变化，已中止：{rel}"),
    )
}

impl Drop for CloneStage {
    fn drop(&mut self) {
        if self.live {
            if let Some(copying) = self.copying.take() {
                drop(copying.reader);
                let _ = copying.writer.abort();
            }
            let _ = self.conn.call::<()>(Request::Abort, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DirectoryProof;
    use crate::linux::wire::{Failure, Value, options, peer_uid, receive, send};
    use crate::linux::{root::Root, server};
    use std::fs;
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt};
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    fn session(
        client: UnixStream,
        server: UnixStream,
        root: Arc<Root>,
        lock: Arc<Mutex<()>>,
    ) -> Connection {
        std::thread::spawn(move || {
            let uid = peer_uid(&server).unwrap();
            let result = server::session(server, &root, "test", &lock, uid);
            match result {
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => Ok(()),
                other => other,
            }
        });
        Connection {
            stream: Arc::new(Mutex::new(Some(client))),
            generation: "test".into(),
            root: None,
            binary: false,
        }
    }

    struct Fixture {
        base: std::path::PathBuf,
        root: Arc<Root>,
        lock: Arc<Mutex<()>>,
    }
    impl Fixture {
        fn new() -> io::Result<Self> {
            let base = std::env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
            fs::create_dir(&base)?;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(base.join(".stage"))?;
            Self::open(base)
        }
        fn open(base: std::path::PathBuf) -> io::Result<Self> {
            let root = Arc::new(Root::new(
                fs::File::open(&base)?,
                ".stage".into(),
                unsafe { libc::geteuid() },
            )?);
            Ok(Self {
                base,
                root,
                lock: Arc::new(Mutex::new(())),
            })
        }
        fn connect(&self) -> io::Result<Connection> {
            let (client, server) = UnixStream::pair()?;
            options(&client)?;
            options(&server)?;
            Ok(session(
                client,
                server,
                self.root.clone(),
                self.lock.clone(),
            ))
        }
        fn begin(
            &self,
            source: &str,
            target: &str,
            expected: Option<&DirectoryProof>,
            exclude: &[&str],
        ) -> io::Result<CloneStage> {
            let stage_conn = self.connect()?;
            let exclude = exclude.iter().map(|name| name.to_string()).collect();
            CloneStage::assemble(stage_conn, source, target, expected, exclude)
        }
        fn staging_entries(&self) -> usize {
            fs::read_dir(self.base.join(".stage"))
                .expect("staging readable")
                .count()
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    fn seed(f: &Fixture, name: &str) -> io::Result<std::path::PathBuf> {
        let game = f.base.join(name);
        fs::create_dir(&game)?;
        Ok(game)
    }

    /// 统计目录内全部对象（含目录与链接，含根本身）。
    fn walk_entries(path: &std::path::Path) -> usize {
        1 + fs::read_dir(path)
            .expect("readable")
            .map(|item| {
                let item = item.expect("entry");
                if item.file_type().expect("type").is_dir() {
                    walk_entries(&item.path())
                } else {
                    1
                }
            })
            .sum::<usize>()
    }

    /// 统计目录内全部普通文件的字节数（不含符号链接）。
    fn walk_bytes(path: &std::path::Path) -> u64 {
        fs::read_dir(path)
            .expect("readable")
            .map(|item| {
                let item = item.expect("entry");
                let kind = item.file_type().expect("type");
                if kind.is_dir() {
                    walk_bytes(&item.path())
                } else if kind.is_symlink() {
                    0
                } else {
                    item.metadata().expect("meta").len()
                }
            })
            .sum()
    }

    #[test]
    fn clone_copies_tree_preserving_modes_links_and_hardlinks() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::write(game.join("run.sh"), b"#!/bin/sh\necho hi")?;
        fs::set_permissions(game.join("run.sh"), fs::Permissions::from_mode(0o755))?;
        fs::write(game.join("secret"), b"key")?;
        fs::set_permissions(game.join("secret"), fs::Permissions::from_mode(0o600))?;
        fs::write(game.join("suid"), b"bin")?;
        fs::set_permissions(game.join("suid"), fs::Permissions::from_mode(0o4755))?;
        fs::create_dir(game.join("sub"))?;
        fs::write(game.join("sub/inner"), b"data")?;
        fs::create_dir(game.join("sub/.gsm-mc-saves"))?;
        fs::write(game.join("sub/.gsm-mc-saves/world"), b"nested")?;
        fs::set_permissions(game.join("sub"), fs::Permissions::from_mode(0o555))?;
        fs::create_dir(game.join("empty"))?;
        fs::write(game.join(".hidden"), b"dot")?;
        fs::create_dir(game.join("bin"))?;
        fs::create_dir(game.join("lib"))?;
        fs::write(game.join("lib/v1.so"), b"so")?;
        std::os::unix::fs::symlink("../lib/v1.so", game.join("bin/current"))?;
        fs::write(game.join("data"), b"linked")?;
        fs::hard_link(game.join("data"), game.join("link2"))?;
        let big: Vec<u8> = (0..300 * 1024u32).map(|i| (i % 251) as u8).collect();
        fs::write(game.join("big.bin"), &big)?;
        fs::create_dir(game.join(".gsm-mc-saves"))?;
        fs::write(game.join(".gsm-mc-saves/world"), b"top")?;
        for index in 0..200 {
            fs::write(game.join(format!("fill{index:03}")), [b'x'])?;
        }
        let excluded_walk = walk_entries(&game.join(".gsm-mc-saves"));
        let expected_entries = walk_entries(&game) - excluded_walk - 1;

        let mut stage = f.begin("/game", "/clone-target", None, &[".gsm-mc-saves"])?;
        let mut phases = Vec::new();
        let receipt = loop {
            match stage.advance(1, 64 * 1024)? {
                CloneStep::Continue(progress) => {
                    if phases.last() != Some(&progress.phase) {
                        phases.push(progress.phase);
                    }
                }
                CloneStep::Done(receipt) => break receipt,
            }
        };
        assert_eq!(
            phases,
            vec![
                ClonePhase::Scanning,
                ClonePhase::Copying,
                ClonePhase::Committing
            ]
        );
        assert_eq!(receipt.excluded_top_level, vec![".gsm-mc-saves"]);
        let target = f.base.join("clone-target");
        assert_eq!(receipt.entries, expected_entries as u64);
        assert_eq!(walk_entries(&target) - 1, receipt.entries as usize);
        let excluded_bytes = walk_bytes(&game.join(".gsm-mc-saves"));
        assert_eq!(receipt.bytes, walk_bytes(&game) - excluded_bytes);
        assert!(!target.join(".gsm-mc-saves").exists());
        assert_eq!(fs::read(target.join("sub/.gsm-mc-saves/world"))?, b"nested");
        assert_eq!(fs::read(target.join("big.bin"))?, big);
        let mode = |path: &std::path::Path| path.metadata().unwrap().mode() & 0o7777;
        assert_eq!(mode(&target.join("run.sh")), 0o755);
        assert_eq!(mode(&target.join("secret")), 0o600);
        assert_eq!(mode(&target.join("suid")), 0o755);
        assert_eq!(mode(&target.join("sub")), 0o555);
        assert_eq!(mode(&target.join("sub/inner")), 0o644);
        assert!(target.join("empty").is_dir());
        assert_eq!(fs::read(target.join(".hidden"))?, b"dot");
        let link = fs::symlink_metadata(target.join("bin/current"))?;
        assert!(link.is_symlink());
        assert_eq!(
            fs::read_link(target.join("bin/current"))?,
            std::path::Path::new("../lib/v1.so")
        );
        for name in ["data", "link2"] {
            let meta = fs::metadata(target.join(name))?;
            assert_eq!(fs::read(target.join(name))?, b"linked");
            assert_eq!(meta.nlink(), 1, "{name} must be an independent copy");
        }
        assert_eq!(fs::metadata(game.join("link2"))?.nlink(), 2);
        assert_eq!(f.staging_entries(), 0);
        // 非 root 环境下夹具 Drop 需要 0o555 目录具备写权限才能整树删除；
        // 断言完成后恢复权限，避免 TempDir 残留。
        for path in [game.join("sub"), target.join("sub")] {
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    #[test]
    fn clone_excludes_only_top_level_socket_before_inspection() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        let _socket = std::os::unix::net::UnixListener::bind(game.join("runtime.sock"))?;
        let run = |target: &str, exclude: &[&str]| -> io::Result<()> {
            let mut stage = f.begin("/game", target, None, exclude)?;
            while let CloneStep::Continue(_) = stage.advance(1, 64 * 1024)? {}
            Ok(())
        };
        assert_eq!(
            run("/rejected", &[]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        for i in 0..SCAN_PAGE {
            fs::write(game.join(format!("z{i}")), b"ok")?;
        }
        let exclude = &["runtime.sock"];
        run("/copy", exclude)?;
        assert!(!f.base.join("copy/runtime.sock").try_exists()?);
        assert_eq!(fs::read_dir(f.base.join("copy"))?.count(), SCAN_PAGE);

        fs::create_dir(game.join("sub"))?;
        let _nested = std::os::unix::net::UnixListener::bind(game.join("sub/runtime.sock"))?;
        assert_eq!(
            run("/nested", exclude).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        Ok(())
    }

    #[test]
    fn clone_rejects_bad_links_fifo_and_cleans_staging() -> io::Result<()> {
        let cases: Vec<Box<dyn Fn(&std::path::Path) -> io::Result<()>>> = vec![
            Box::new(|game: &std::path::Path| {
                std::os::unix::fs::symlink("../../outside", game.join("bad"))
            }),
            Box::new(|game: &std::path::Path| {
                std::os::unix::fs::symlink("/etc/passwd", game.join("bad"))
            }),
            Box::new(|game: &std::path::Path| {
                let path = game.join("pipe");
                let raw = std::ffi::CString::new(path.as_os_str().as_bytes())
                    .map_err(|_| invalid("bad path"))?;
                if unsafe { libc::mkfifo(raw.as_ptr(), 0o600) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            }),
        ];
        for setup in &cases {
            let base = std::env::temp_dir().join(uuid::Uuid::new_v4().simple().to_string());
            fs::create_dir(&base)?;
            fs::DirBuilder::new()
                .mode(0o700)
                .create(base.join(".stage"))?;
            fs::create_dir(base.join("game"))?;
            setup(&base.join("game"))?;
            let fixture = Fixture::open(base)?;
            let mut stage = fixture.begin("/game", "/target", None, &[])?;
            let error = loop {
                match stage.advance(4, 1024 * 1024) {
                    Ok(CloneStep::Continue(_)) => continue,
                    Ok(CloneStep::Done(_)) => panic!("clone should have failed"),
                    Err(error) => break error,
                }
            };
            let _ = stage.abort();
            let message = error.to_string();
            assert!(
                message.contains("bad") || message.contains("pipe"),
                "{message}"
            );
            assert!(!fixture.base.join("target").exists(), "{message}");
            let staging = fs::read_dir(fixture.base.join(".stage"))?.count();
            assert_eq!(staging, 0, "{message}");
        }
        Ok(())
    }

    #[test]
    fn clone_refuses_existing_self_nested_and_root_targets() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::write(game.join("f"), b"x")?;
        fs::create_dir(f.base.join("other"))?;
        for (source, target, needle) in [
            ("/game", "/other", "目标目录已存在"),
            ("/game", "/game", "目标目录已存在"),
            ("/game", "/game/inside", "位于源目录内部"),
            ("/game", "/", "目标目录不能是文件授权根"),
            ("/", "/x", "源目录不能是文件授权根"),
        ] {
            let error = f
                .begin(source, target, None, &[])
                .err()
                .expect("expected refusal")
                .to_string();
            assert!(error.contains(needle), "{source} -> {target}: {error}");
        }
        assert!(f.begin("/nope", "/x", None, &[]).is_err());
        assert!(f.begin("/game/f", "/x", None, &[]).is_err());
        let wrong = DirectoryProof {
            identity: "9:9".into(),
            birth: Some("0".into()),
        };
        assert!(f.begin("/game", "/valid", Some(&wrong), &[]).is_err());
        assert!(!f.base.join("valid").exists());
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    #[test]
    fn clone_abort_and_drop_leave_no_staging_or_target() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        let payload = vec![7u8; 2 * 1024 * 1024];
        fs::write(game.join("big"), &payload)?;
        let mut stage = f.begin("/game", "/target", None, &[])?;
        stage.advance(2, 64 * 1024)?;
        stage.abort()?;
        assert!(!f.base.join("target").exists());
        assert_eq!(f.staging_entries(), 0);
        let mut stage = f.begin("/game", "/target", None, &[])?;
        stage.advance(2, 64 * 1024)?;
        drop(stage);
        assert!(!f.base.join("target").exists());
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    #[test]
    fn clone_publishes_empty_source_and_survives_reuse() -> io::Result<()> {
        let f = Fixture::new()?;
        seed(&f, "empty-source")?;
        let mut stage = f.begin("/empty-source", "/target", None, &[])?;
        let receipt = loop {
            match stage.advance(4, 64 * 1024)? {
                CloneStep::Continue(_) => continue,
                CloneStep::Done(receipt) => break receipt,
            }
        };
        assert_eq!(receipt.entries, 0);
        assert_eq!(receipt.bytes, 0);
        assert!(f.base.join("target").is_dir());
        assert_eq!(f.staging_entries(), 0);
        // 同一夹具内再次克隆到另一个目标，验证会话与暂存复用正常。
        let mut stage = f.begin("/empty-source", "/target-2", None, &[])?;
        loop {
            match stage.advance(4, 64 * 1024)? {
                CloneStep::Continue(_) => continue,
                CloneStep::Done(_) => break,
            }
        }
        assert!(f.base.join("target-2").is_dir());
        Ok(())
    }

    /// B3：克隆期间源路径被移换再还原，发布内容必须始终来自固定的源目录
    /// 句柄，绝不混入移换期间放在源路径上的 impostor 内容。
    #[test]
    fn pinned_source_handle_never_copies_a_swapped_impostor() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        // 超过一页（128 项）的文件树，确保换目录发生在两页扫描之间。
        for index in 0..200 {
            fs::write(
                game.join(format!("file{index:03}")),
                [b'a' + (index % 26) as u8],
            )?;
        }
        let mut stage = f.begin("/game", "/target", None, &[])?;
        stage.advance(1, 64 * 1024)?;
        // 换走源目录 A，并在原路径放上不同的 impostor 目录。
        fs::rename(&game, f.base.join("game-real"))?;
        let impostor = seed(&f, "game")?;
        fs::write(impostor.join("file200-impostor"), b"impostor")?;
        // 后续扫描/复制全部相对固定句柄；impostor 内容不得进入计划。
        loop {
            match stage.advance(4, 1024 * 1024)? {
                CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => {
                    break;
                }
                CloneStep::Continue(_) => continue,
                CloneStep::Done(_) => panic!("publish must wait for the restored source path"),
            }
        }
        // 发布前换回源路径，使提交前的路径复核通过；但内容必须仍是 A 的。
        fs::remove_dir_all(&impostor)?;
        fs::rename(f.base.join("game-real"), &game)?;
        let receipt = stage.advance(4, 1024 * 1024)?;
        let CloneStep::Done(receipt) = receipt else {
            panic!("expected Done, got {receipt:?}");
        };
        assert_eq!(receipt.entries, 200);
        let target = f.base.join("target");
        assert_eq!(fs::read(target.join("file000"))?, b"a");
        assert_eq!(fs::read(target.join("file199"))?, b"r");
        assert!(!target.join("file200-impostor").exists());
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// B3：克隆期间源目录被永久移走后，发布必须拒绝，不得产出半换包目标。
    #[test]
    fn publish_refuses_when_source_path_no_longer_holds_the_proof() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::write(game.join("data"), b"value")?;
        let mut stage = f.begin("/game", "/target", None, &[])?;
        stage.advance(4, 1024 * 1024)?;
        stage.advance(4, 1024 * 1024)?;
        fs::rename(&game, f.base.join("game-moved"))?;
        let error = stage
            .advance(4, 1024 * 1024)
            .err()
            .expect("publish refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let _ = stage.abort();
        assert!(!f.base.join("target").exists());
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// B4：执行器侧同样验证暂存树内符号链接链，并只允许克隆会话建链接。
    #[test]
    fn executor_rejects_chain_escapes_and_non_clone_stage_symlink() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::write(game.join("data"), b"value")?;
        // 普通 BeginDirectory 会话不允许 StageSymlink。
        let mut conn = f.connect()?;
        conn.open::<()>(Request::BeginDirectory {
            path: "normal".into(),
        })?;
        assert!(
            conn.call::<()>(
                Request::StageSymlink {
                    path: "normal/link".into(),
                    link: "data".into(),
                },
                false,
            )
            .is_err()
        );
        let _ = conn.call::<()>(Request::Abort, false);
        // 绝对链接在执行器写入前即被词法拒绝。
        let mut conn = f.connect()?;
        conn.open::<CloneBeginInfo>(Request::CloneBegin {
            source: "/game".into(),
            target: "/target".into(),
            expected: None,
        })?;
        assert!(
            conn.call::<()>(
                Request::StageSymlink {
                    path: "bad".into(),
                    link: "/etc/passwd".into(),
                },
                false,
            )
            .is_err()
        );
        let _ = conn.call::<()>(Request::Abort, false);
        // 链式逃逸（jump -> . 且 out -> jump/../outside）在发布前被拦截。
        let mut conn = f.connect()?;
        conn.open::<CloneBeginInfo>(Request::CloneBegin {
            source: "/game".into(),
            target: "/target-2".into(),
            expected: None,
        })?;
        for (path, link) in [("jump", "."), ("out", "jump/../outside")] {
            conn.call::<()>(
                Request::StageSymlink {
                    path: path.into(),
                    link: link.into(),
                },
                false,
            )?;
        }
        let error = conn
            .call::<()>(Request::CommitCloneInheriting {}, true)
            .err()
            .expect("chain escape refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert!(!f.base.join("target-2").exists());
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// B5：暂存树中已有合法相对符号链接时，取消清理仍 100% 干净。
    #[test]
    fn abort_cleans_staging_that_already_holds_symlinks() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::create_dir(game.join("lib"))?;
        fs::write(game.join("lib/v1.so"), b"so")?;
        fs::create_dir(game.join("bin"))?;
        std::os::unix::fs::symlink("../lib/v1.so", game.join("bin/current"))?;
        let mut stage = f.begin("/game", "/target", None, &[])?;
        // 推进到复制阶段（链接已写入暂存树）再取消。
        stage.advance(4, 1024 * 1024)?;
        stage.advance(4, 1024 * 1024)?;
        stage.abort()?;
        assert!(!f.base.join("target").exists());
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// 非 root 回归：暂存树内的子目录已被 StageChmod 收紧为 0o555 后取消
    /// 或发布冲突，清理必须 100% 干净（旧实现对 0o555 子目录 unlinkat 报
    /// EACCES，在 ubuntu 非 root CI 与非 root 执行器上必现暂存残留）。
    #[test]
    fn abort_and_conflict_clean_staging_with_readonly_subdirs() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::create_dir(game.join("sub"))?;
        fs::write(game.join("sub/inner"), b"data")?;
        fs::create_dir(game.join("sub/nested"))?;
        fs::write(game.join("sub/nested/deep"), b"deep")?;
        fs::set_permissions(game.join("sub"), fs::Permissions::from_mode(0o555))?;
        // 推进到 Committing：0o555 权限位已随分步恢复写入暂存树。
        let to_committing = |target: &str| -> io::Result<CloneStage> {
            let mut stage = f.begin("/game", target, None, &[])?;
            loop {
                match stage.advance(4, 1024 * 1024)? {
                    CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => {
                        return Ok(stage);
                    }
                    CloneStep::Continue(_) => continue,
                    CloneStep::Done(_) => panic!("clone should not have published yet"),
                }
            }
        };
        // 场景一：只读子目录已在暂存树内时显式取消。
        to_committing("/target")?.abort()?;
        assert!(!f.base.join("target").exists());
        assert_eq!(f.staging_entries(), 0);
        // 场景二：发布前目标被抢占，冲突即确定失败且暂存自动清空。
        let mut stage = to_committing("/target")?;
        fs::create_dir(f.base.join("target"))?;
        let error = stage.advance(4, 1024 * 1024).err().expect("conflict");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        stage.abort()?;
        assert_eq!(f.staging_entries(), 0);
        // 非 root 环境下夹具 Drop 需要 0o555 目录具备写权限；恢复源目录。
        fs::set_permissions(game.join("sub"), fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// B8：源根目录自身的权限位（含 0o555 与被剥离的 setgid）在发布前恢复。
    #[test]
    fn clone_restores_source_root_directory_mode() -> io::Result<()> {
        let f = Fixture::new()?;
        for (root_mode, expected) in [(0o755, 0o755), (0o555, 0o555), (0o2755, 0o755)] {
            let game = seed(&f, &format!("src{root_mode:o}"))?;
            fs::write(game.join("data"), b"value")?;
            fs::set_permissions(&game, fs::Permissions::from_mode(root_mode))?;
            let mut stage = f.begin(
                &format!("/src{root_mode:o}"),
                &format!("/dst{root_mode:o}"),
                None,
                &[],
            )?;
            loop {
                match stage.advance(4, 64 * 1024)? {
                    CloneStep::Continue(_) => continue,
                    CloneStep::Done(_) => break,
                }
            }
            let mode = f.base.join(format!("dst{root_mode:o}")).metadata()?.mode() & 0o7777;
            assert_eq!(mode, expected, "root mode {root_mode:o}");
            // 非 root 环境下夹具 Drop 需要 0o555 目录具备写权限才能整树
            // 删除；断言完成后恢复源与已发布目标的权限，避免 TempDir 残留。
            for path in [
                f.base.join(format!("src{root_mode:o}")),
                f.base.join(format!("dst{root_mode:o}")),
            ] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            }
        }
        Ok(())
    }

    /// B10：发布前目标被抢占时返回确定的 AlreadyExists，服务端已清理暂存，
    /// 客户端 abort 仍成功，绝不升级为结果未知。
    #[test]
    fn publish_conflict_is_a_definite_failure_with_clean_staging() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::write(game.join("data"), b"value")?;
        let mut stage = f.begin("/game", "/target", None, &[])?;
        loop {
            match stage.advance(4, 1024 * 1024)? {
                CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => {
                    break;
                }
                CloneStep::Continue(_) => continue,
                CloneStep::Done(_) => panic!("clone should not have published"),
            }
        }
        // 抢占创建目标目录并放入无关内容。
        fs::create_dir(f.base.join("target"))?;
        fs::write(f.base.join("target/marker"), b"unrelated")?;
        let error = stage.advance(4, 1024 * 1024).err().expect("conflict");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        stage.abort()?;
        assert_eq!(
            fs::read(f.base.join("target/marker"))?,
            b"unrelated",
            "抢占目标不得被改动"
        );
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// NIT 3：大单文件分块后实时累加字节进度，无需等 EOF。
    #[test]
    fn byte_progress_advances_per_chunk_before_eof() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        let payload: Vec<u8> = (0..4 * 64 * 1024).map(|i| (i % 251) as u8).collect();
        fs::write(game.join("big.bin"), &payload)?;
        let mut stage = f.begin("/game", "/target", None, &[])?;
        stage.advance(4, 64 * 1024)?; // 扫描
        let mut seen = Vec::new();
        loop {
            match stage.advance(4, 64 * 1024)? {
                CloneStep::Continue(progress) => {
                    if progress.phase == ClonePhase::Copying {
                        seen.push(progress.copied_bytes);
                    }
                }
                CloneStep::Done(receipt) => {
                    assert_eq!(receipt.bytes, payload.len() as u64);
                    break;
                }
            }
        }
        assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]), "{seen:?}");
        assert!(
            seen.iter().any(|v| *v > 0 && *v < payload.len() as u64),
            "分块进度必须早于 EOF 上报：{seen:?}"
        );
        assert_eq!(fs::read(f.base.join("target/big.bin"))?, payload);
        Ok(())
    }

    /// NIT 3：条目预算让大量空文件的克隆按步让出，进度单调平滑。
    #[test]
    fn entry_budget_yields_between_steps_for_many_small_files() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        for index in 0..200 {
            fs::write(game.join(format!("empty{index:03}")), [])?;
        }
        let mut stage = f.begin("/game", "/target", None, &[])?;
        stage.advance(4, 64 * 1024)?; // 扫描
        let mut steps = 0;
        let mut last = 0;
        loop {
            match stage.advance(4, 64 * 1024)? {
                CloneStep::Continue(progress) if progress.phase == ClonePhase::Copying => {
                    steps += 1;
                    assert!(progress.copied_entries >= last);
                    last = progress.copied_entries;
                }
                CloneStep::Continue(_) => continue,
                CloneStep::Done(receipt) => {
                    assert_eq!(receipt.entries, 200);
                    break;
                }
            }
        }
        assert!(steps > 2, "200 个条目应按 64/步让出至少 3 步，实际 {steps}");
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// B9：克隆专用读超时覆盖超过 3 秒默认值的慢响应，不断链不误报。
    #[test]
    fn slow_executor_reply_within_clone_timeout_keeps_the_session() -> io::Result<()> {
        let (conn, mut server) = {
            let (client, server) = UnixStream::pair()?;
            options(&client)?;
            options(&server)?;
            (
                Connection {
                    stream: Arc::new(Mutex::new(Some(client))),
                    generation: "test".into(),
                    root: None,
                    binary: false,
                },
                server,
            )
        };
        conn.set_timeouts(CLONE_TIMEOUT)?;
        let worker = std::thread::spawn(move || -> io::Result<()> {
            let _: Call = receive(&mut server)?;
            // 模拟超过 3 秒默认超时的慢响应（列大目录或单文件提交刷盘）。
            std::thread::sleep(Duration::from_millis(3200));
            send(&mut server, &Result::<_, Failure>::Ok(Value::Unit(())))
        });
        conn.call::<()>(
            Request::CloneStat {
                path: "slow".into(),
            },
            false,
        )?;
        worker.join().unwrap()?;
        Ok(())
    }

    /// B5：CloneBegin 慢回执（超过 3 秒默认超时）经过 assemble 实际路径
    /// 验证不断链；超时必须在 conn.open 之前放宽。
    #[test]
    fn assemble_tolerates_slow_clone_begin_reply() -> io::Result<()> {
        use crate::linux::wire::{BODY_VERSION, Opened};
        let (client, mut server) = {
            let (client, server) = UnixStream::pair()?;
            options(&client)?;
            options(&server)?;
            (client, server)
        };
        let worker = std::thread::spawn(move || -> io::Result<()> {
            let call: Call = receive(&mut server)?;
            let Call::Scoped(scope) = call else {
                return Err(invalid("expected scoped clone begin frame"));
            };
            assert!(matches!(scope.request, Request::CloneBegin { .. }));
            // 模拟固定源句柄与大目录扫描的慢回执：超过 3 秒默认超时。
            std::thread::sleep(Duration::from_millis(3200));
            let info = CloneBeginInfo {
                source: DirectoryProof {
                    identity: "1:2".into(),
                    birth: Some("0".into()),
                },
                uid: 1000,
                gid: 1000,
            };
            send(
                &mut server,
                &Result::<_, Failure>::Ok(Opened::Negotiated(
                    BODY_VERSION,
                    Value::CloneBegin(info),
                )),
            )
        });
        let conn = Connection {
            stream: Arc::new(Mutex::new(Some(client))),
            generation: "test".into(),
            root: None,
            binary: false,
        };
        let stage = CloneStage::assemble(conn, "/game", "/target", None, Vec::new())?;
        worker.join().unwrap()?;
        drop(stage);
        Ok(())
    }

    /// B1：克隆会话内的普通 Commit/CommitInheriting 一律拒绝；发布只允许
    /// 经 CommitCloneInheriting，防止绕过整表链接校验与源证明复核。
    #[test]
    fn clone_session_rejects_plain_commit_publications() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        fs::write(game.join("data"), b"value")?;
        for (index, request) in [
            Request::Commit,
            Request::CommitInheriting {
                reference: ".".into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let mut conn = f.connect()?;
            conn.open::<CloneBeginInfo>(Request::CloneBegin {
                source: "/game".into(),
                target: format!("/target-{index}"),
                expected: None,
            })?;
            let error = conn
                .call::<()>(request, true)
                .err()
                .expect("普通提交不得在克隆会话内发布");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            assert!(!f.base.join(format!("target-{index}")).exists());
            assert_eq!(f.staging_entries(), 1, "暂存树保留待显式取消");
            conn.call::<()>(Request::Abort, false)?;
        }
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }

    /// NIT 2：大量空目录的 StageChmod 分步恢复，每步最多 STEP_ENTRIES 项，
    /// Committing 阶段多次让出，取消始终即时响应。
    #[test]
    fn chmod_restores_yield_in_steps_for_many_empty_dirs() -> io::Result<()> {
        let f = Fixture::new()?;
        let game = seed(&f, "game")?;
        for index in 0..200 {
            fs::create_dir(game.join(format!("d{index:03}")))?;
        }
        let mut stage = f.begin("/game", "/target", None, &[])?;
        let mut steps = 0;
        loop {
            match stage.advance(4, 1024 * 1024)? {
                CloneStep::Continue(progress) if progress.phase == ClonePhase::Committing => {
                    steps += 1;
                }
                CloneStep::Continue(_) => continue,
                CloneStep::Done(_) => break,
            }
        }
        assert!(
            steps >= 4,
            "200 个目录权限应按 64/步分步恢复，实际 {steps} 步"
        );
        assert_eq!(f.staging_entries(), 0);
        Ok(())
    }
}
