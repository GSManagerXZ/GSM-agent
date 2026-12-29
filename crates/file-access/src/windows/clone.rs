//! Windows 目录克隆驱动：进程内扫描、复制与私有暂存目录的原子发布。
//! 拒绝重解析点逃逸、目录联接与跨授权根的对象；符号链接尽力重建。

use super::*;
use crate::clone::{
    CloneNode, ClonePhase, CloneProgress, CloneReceipt, CloneStep, MAX_CLONE_DEPTH, MAX_CLONE_PATH,
    lookup_key, normalize_link, parse_symlink_reparse, reject_same_identity, verify_link_chains,
};
use crate::windows::binding::proof;
use std::collections::{BTreeMap, VecDeque};
use std::os::windows::io::AsRawHandle;

const DIRECTORY_ATTRIBUTE: u32 = 0x10;
const FSCTL_GET_REPARSE_POINT: u32 = 0x900A8;
const SYMLINK_TAG: u32 = 0xA000_000C;
const MOUNT_POINT_TAG: u32 = 0xA000_0003;
/// 单次推进最多处理的条目数；小文件与空目录密集的树按步让出。
const STEP_ENTRIES: u64 = 64;

struct DirFrame {
    dir: File,
    rel: String,
    after: Option<String>,
    pending: VecDeque<CloneNode>,
    exhausted: bool,
}

enum Plan {
    Dir {
        rel: String,
        identity: String,
    },
    File {
        rel: String,
        size: u64,
        identity: String,
    },
    Link {
        rel: String,
        link: String,
    },
}

struct Copying {
    rel: String,
    source: File,
    writer: Stage,
    expected: Entry,
    written: u64,
    eof: bool,
}

pub(crate) struct CloneStage {
    exclude: Vec<String>,
    source_dir: File,
    stack: Vec<DirFrame>,
    plan: VecDeque<Plan>,
    /// 待发布符号链接表；扫描完成后整体做链式越界复核。
    links: BTreeMap<String, String>,
    totals: Option<(u64, u64)>,
    found: u64,
    found_bytes: u64,
    done_entries: u64,
    done_bytes: u64,
    // 声明顺序即 Drop 顺序：在途暂存文件先关闭，暂存树随后清理。
    copying: Option<Copying>,
    stage: Option<TreeStage>,
    committing: bool,
    live: bool,
}

impl CloneStage {
    pub(crate) fn begin(
        client: &Client,
        request: &crate::clone::CloneRequest<'_>,
    ) -> io::Result<Self> {
        client.check(request.generation)?;
        let exclude = crate::clone::validated_excludes(request.exclude_top_level)?;
        let source = path_arg(request.source)?;
        let target = path_arg(request.target)?;
        let (source_root, source_parts) = split(source)?;
        if source_parts.is_empty() {
            return Err(invalid("源目录不能是驱动器或共享根目录"));
        }
        let source_dir = descend(source_root, &source_parts)?;
        let frame_dir = source_dir.try_clone()?;
        let proof = proof(&source_dir)?;
        if let Some(expected) = request.expected_source
            && *expected != proof
        {
            return Err(changed());
        }
        let (target_root, target_parts) = split(target)?;
        if target_parts.is_empty() {
            return Err(invalid("目标目录不能是驱动器或共享根目录"));
        }
        let source_id = entry(Path::new(""), &source_dir)?.identity;
        // B7：先检查卷根自身。SUBST 映射等别名会让父路径循环为空，
        // 只有卷根句柄的身份比较能拦住「暂存和目标直接建进源树内部」。
        reject_same_identity(&source_id, &entry(Path::new(""), &target_root)?.identity)?;
        let mut parent = target_root;
        for part in &target_parts[..target_parts.len() - 1] {
            parent = child(&parent, part, 0x21, true, 1, false)?;
            reject_same_identity(&source_id, &entry(Path::new(""), &parent)?.identity)?;
        }
        // B3：SUBST X: -> C:\game\sub 之类的映射会把真实物理祖先隐藏在
        // 父路径循环之外（卷根 ID 只等于 sub、父循环为空）。取回固定父
        // 句柄的最终物理路径，对全部真实祖先逐级核查卷号+文件 ID，
        // 拒绝任何落入源树内部的暂存与目标位置。
        for ancestor in physical_ancestors(&parent)? {
            let Ok((root, parts)) = split(&ancestor) else {
                // 卷前缀等无法作为目录打开的祖先（如 UNC 服务器段）直接跳过。
                continue;
            };
            let dir = descend(root, &parts)?;
            reject_same_identity(&source_id, &entry(Path::new(""), &dir)?.identity)?;
        }
        let name = target_parts.last().expect("checked non-empty").clone();
        match child(&parent, &name, 0, false, 1, false) {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "目标目录已存在，无法克隆",
                ));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        // 保存发布守卫：源句柄允许共享删除，提交阶段源目录可能被改名并
        // 在原址重建，目标父目录也可能在重试间被换；每次改名发布前按
        // 共享模式 3 逐级重开两条路径，比对开始时固定的源证明与目标父
        // 身份，不符即拒绝发布旧树，并把句柄保持到改名返回。
        let guard = PublishGuard {
            source_path: source.to_path_buf(),
            source_proof: proof.clone(),
            parent_path: target
                .parent()
                .ok_or_else(|| invalid("目标目录不能是驱动器或共享根目录"))?
                .to_path_buf(),
            parent_identity: entry(Path::new(""), &parent)?.identity,
        };
        // B7：用校验通过并固定的父目录句柄直接创建暂存目录，
        // 避免按路径重解析产生 TOCTOU。
        let mut staged_tree = TreeStage::create_at(parent.try_clone()?, name.clone())?;
        staged_tree.set_publish_guard(guard);
        let stage = Some(staged_tree);
        Ok(Self {
            exclude,
            source_dir,
            stack: vec![DirFrame {
                dir: frame_dir,
                rel: String::new(),
                after: None,
                pending: VecDeque::new(),
                exhausted: false,
            }],
            plan: VecDeque::new(),
            links: BTreeMap::new(),
            totals: None,
            found: 0,
            found_bytes: 0,
            done_entries: 0,
            done_bytes: 0,
            copying: None,
            stage,
            committing: false,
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
            verify_link_chains(&self.links, true)?;
            self.totals = Some((self.found, self.found_bytes));
        }
        let (total_entries, total_bytes) = self.totals.expect("totals set");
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
        if !self.committing {
            self.committing = true;
            return Ok(CloneStep::Continue(CloneProgress {
                phase: ClonePhase::Committing,
                copied_entries: self.done_entries,
                total_entries: Some(total_entries),
                copied_bytes: self.done_bytes,
                total_bytes: Some(total_bytes),
            }));
        }
        // B7：提交改为借用式；改名冲突（如目标被抢占）时保留暂存对象，
        // 由调用方显式 abort 并如实上报清理结果，绝不静默吞掉清理失败。
        let stage = self
            .stage
            .as_mut()
            .ok_or_else(|| invalid_message("克隆事务已结束".into()))?;
        // B2：提交前先读暂存句柄的真实身份，供插件与目标绑定严格比对。
        let stage_proof = stage.proof()?;
        stage.commit_with_retry()?;
        self.live = false;
        Ok(CloneStep::Done(CloneReceipt {
            entries: self.done_entries,
            bytes: self.done_bytes,
            excluded_top_level: self.exclude.clone(),
            proof: stage_proof,
        }))
    }

    pub(crate) fn abort(mut self) -> io::Result<()> {
        if !self.live {
            return Err(invalid_message("克隆事务已结束".into()));
        }
        if let Some(copying) = self.copying.take() {
            drop(copying.source);
            copying.writer.abort()?;
        }
        match self.stage.take() {
            // B7：发布失败后暂存对象仍然保留；显式 abort 必须清理并如实
            // 传播清理失败，让插件能把不确定结果升级为结果未知。
            Some(stage) => stage.abort()?,
            // B10：发布阶段暂存对象已由其 Drop 自动清理；视为已清理成功，
            // 让插件保留发布前的确定失败而不升级为结果未知。
            None => (),
        }
        self.live = false;
        Ok(())
    }

    fn scan(&mut self, mut pages: usize) -> io::Result<bool> {
        while pages > 0 {
            loop {
                let parent = match self.stack.last() {
                    None => return Ok(true),
                    Some(frame) => frame.dir.try_clone()?,
                };
                let next = match self.stack.last_mut() {
                    None => return Ok(true),
                    Some(frame) => frame
                        .pending
                        .pop_front()
                        .map(|node| (node, frame.rel.clone())),
                };
                let Some((node, parent_rel)) = next else {
                    break;
                };
                self.absorb(node, &parent, &parent_rel)?;
            }
            let Some(frame) = self.stack.last_mut() else {
                return Ok(true);
            };
            if frame.exhausted {
                self.stack.pop();
                continue;
            }
            let after = frame.after.clone();
            let page = list_dir(&frame.dir, after.as_deref(), SCAN_PAGE)?;
            let frame = self.stack.last_mut().expect("frame alive");
            frame.after = page.last().map(|item| item.name.clone());
            frame.exhausted = page.len() < SCAN_PAGE;
            for item in page {
                if item.kind == EntryKind::Directory
                    && crate::clone::excluded_backup(&item.name, &self.exclude)
                {
                    continue;
                }
                if frame.rel.is_empty() && !self.exclude.is_empty() {
                    let key = lookup_key(&item.name, true);
                    if self
                        .exclude
                        .iter()
                        .any(|name| lookup_key(name, true) == key)
                    {
                        continue;
                    }
                }
                frame.pending.push_back(classify(&frame.dir, item)?);
            }
            pages -= 1;
        }
        Ok(false)
    }

    fn absorb(&mut self, node: CloneNode, parent: &File, parent_rel: &str) -> io::Result<()> {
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
        match node.kind {
            CloneKind::Directory => {
                let dir = child(parent, OsStr::new(&node.name), 0x21, true, 1, false)?;
                self.plan.push_back(Plan::Dir {
                    rel: rel.clone(),
                    identity: node.identity,
                });
                self.stack.push(DirFrame {
                    dir,
                    rel,
                    after: None,
                    pending: VecDeque::new(),
                    exhausted: false,
                });
            }
            CloneKind::Link => {
                let link = node.link.clone().unwrap_or_default();
                normalize_link(parent_rel, &link, true).map_err(|error| {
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
                    .ok_or_else(|| invalid_message("克隆文件总大小超出计数范围".into()))?;
                self.plan.push_back(Plan::File {
                    rel,
                    size: node.size,
                    identity: node.identity,
                });
            }
        }
        self.found += 1;
        Ok(())
    }

    fn stage(&self) -> io::Result<&TreeStage> {
        self.stage
            .as_ref()
            .ok_or_else(|| invalid_message("克隆事务已结束".into()))
    }

    fn source_dir_at(&self, rel: &str) -> io::Result<File> {
        let mut file = self.source_dir.try_clone()?;
        for part in rel.split('/').filter(|part| !part.is_empty()) {
            file = child(&file, OsStr::new(part), 0x21, true, 1, false)?;
        }
        Ok(file)
    }

    fn copy(&mut self, mut budget: u64) -> io::Result<()> {
        // 条目预算与字节预算并行：单步最多处理 STEP_ENTRIES 个条目后让出。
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
                    let (parent, name) = split_rel(&copying.rel)?;
                    let parent = self.source_dir_at(&parent)?;
                    let current = entry(
                        OsStr::new(&name).as_ref(),
                        &child(&parent, OsStr::new(&name), 1, false, 1, false)?,
                    )?;
                    if current.identity != copying.expected.identity
                        || current.revision != copying.expected.revision
                    {
                        return Err(changed_message(&copying.rel));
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
                Plan::Dir { rel, identity } => {
                    let dir = self.source_dir_at(&rel)?;
                    let current = entry(Path::new(""), &dir)?;
                    if current.identity != identity || current.kind != EntryKind::Directory {
                        return Err(changed_message(&rel));
                    }
                    self.stage()?.mkdir(&rel)?;
                    self.done_entries += 1;
                    handled += 1;
                    budget -= 1;
                }
                Plan::Link { rel, link } => {
                    let (parent, name) = split_rel(&rel)?;
                    let parent = self.source_dir_at(&parent)?;
                    let source = child(&parent, OsStr::new(&name), 1, false, 1, true)?;
                    let directory = source.metadata()?.file_attributes() & DIRECTORY_ATTRIBUTE != 0;
                    self.stage()?.symlink(&rel, &link, directory)?;
                    self.done_entries += 1;
                    handled += 1;
                    budget -= 1;
                }
                Plan::File {
                    rel,
                    size,
                    identity,
                } => {
                    let (parent, name) = split_rel(&rel)?;
                    let parent = self.source_dir_at(&parent)?;
                    let source = child(&parent, OsStr::new(&name), 1, false, 1, false)?;
                    let expected = entry(OsStr::new(&name).as_ref(), &source)?;
                    if expected.kind != EntryKind::File
                        || expected.identity != identity
                        || expected.size != size
                    {
                        return Err(changed_message(&rel));
                    }
                    let writer = self.stage()?.writer(&rel)?;
                    self.copying = Some(Copying {
                        rel,
                        source,
                        writer,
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

    fn copy_chunk(&mut self, copying: &mut Copying, budget: u64) -> io::Result<u64> {
        if budget == 0 {
            return Ok(0);
        }
        let want = budget.min(crate::CHUNK_SIZE as u64) as usize;
        let mut buffer = vec![0u8; want];
        let read = copying.source.read(&mut buffer)?;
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
}

/// 把克隆相对路径拆成父目录路径与末段名称；根级条目父路径为空串。
fn split_rel(rel: &str) -> io::Result<(String, String)> {
    let (parent, name) = rel
        .rsplit_once('/')
        .map_or((String::new(), rel.to_string()), |(p, n)| {
            (p.into(), n.into())
        });
    Ok((parent, name))
}

/// B3：用 GetFinalPathNameByHandleW 取回句柄的最终物理路径及其全部祖先。
/// SUBST/映射盘符会把 `X:\` 背后的 `C:\game\sub` 真实位置隐藏起来，
/// 只有物理路径的祖先链才能暴露「暂存与目标落入源树内部」。
fn physical_ancestors(file: &File) -> io::Result<Vec<std::path::PathBuf>> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFinalPathNameByHandleW(
            file: *mut std::ffi::c_void,
            path: *mut u16,
            len: u32,
            flags: u32,
        ) -> u32;
    }
    let mut len = 1024usize;
    loop {
        let mut buffer = vec![0u16; len];
        // VOLUME_NAME_DOS：返回 `\\?\C:\...` 形式的 DOS 卷最终路径。
        let written = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        };
        if written == 0 {
            return Err(io::Error::last_os_error());
        }
        let written = written as usize;
        if written >= buffer.len() {
            // 缓冲区不足：返回值是需要的长度（含终止 NUL），扩容重试。
            len = written + 1;
            continue;
        }
        buffer.truncate(written);
        let final_path = std::path::PathBuf::from(String::from_utf16_lossy(&buffer));
        return Ok(final_path.ancestors().map(Path::to_path_buf).collect());
    }
}

fn changed_message(rel: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("源条目在克隆期间发生变化，已中止：{rel}"),
    )
}

fn invalid_message(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// 扫描页大小；与常规列目录一致，控制单次推进的本地遍历量。
const SCAN_PAGE: usize = 128;

fn classify(dir: &File, item: Entry) -> io::Result<CloneNode> {
    if item.kind != EntryKind::Other {
        return Ok(CloneNode {
            name: item.name,
            kind: if item.kind == EntryKind::Directory {
                CloneKind::Directory
            } else {
                CloneKind::File
            },
            size: item.size,
            mode: 0,
            link: None,
            identity: item.identity,
        });
    }
    // Other 表示重解析点或非磁盘对象；逐一核实并给出明确错误。
    let file = child(dir, OsStr::new(&item.name), 1, false, 1, true)?;
    let attributes = file.metadata()?.file_attributes();
    if attributes & REPARSE == 0 {
        return Err(invalid_message(format!(
            "源目录包含不支持克隆的特殊文件：{}",
            item.name
        )));
    }
    let link = reparse_target(&file, &item.name)?;
    Ok(CloneNode {
        name: item.name,
        kind: CloneKind::Link,
        size: 0,
        mode: 0,
        link: Some(link),
        identity: item.identity,
    })
}

/// 读取符号链接目标；目录联接与其他重解析点直接拒绝。
fn reparse_target(file: &File, name: &str) -> io::Result<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn DeviceIoControl(
            device: *mut std::ffi::c_void,
            code: u32,
            input: *mut std::ffi::c_void,
            input_len: u32,
            output: *mut std::ffi::c_void,
            output_len: u32,
            returned: *mut u32,
            overlapped: *mut std::ffi::c_void,
        ) -> i32;
    }
    let mut buffer = [0u8; 16 * 1024];
    let mut returned = 0u32;
    if unsafe {
        DeviceIoControl(
            file.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null_mut(),
            0,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if (returned as usize) < 12 {
        return Err(invalid_message(format!("无法读取符号链接目标：{name}")));
    }
    let tag = u32::from_ne_bytes(buffer[..4].try_into().expect("4 bytes"));
    match tag {
        SYMLINK_TAG => {
            // SymbolicLinkReparseBuffer 从 buffer[8] 开始；布局解析与边界
            // 校验在平台无关的 parse_symlink_reparse 内完成（B6）。
            let data = &buffer[8..returned as usize];
            parse_symlink_reparse(data)
                .map_err(|error| invalid_message(format!("无法读取符号链接目标 {name}：{error}")))
        }
        MOUNT_POINT_TAG => Err(invalid_message(format!(
            "源目录包含目录联接（junction），无法克隆：{name}"
        ))),
        _ => Err(invalid_message(format!(
            "源目录包含未支持的重解析点，无法克隆：{name}"
        ))),
    }
}
