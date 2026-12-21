//! The decoder emits validated records. Keep file contents in a single unnamed
//! scratch file, never materialize archive-supplied names as host paths.
use super::*;
use crate::archive::{
    decode,
    limits::Scratch,
    paths::{self, Paths},
};
use std::{
    collections::BTreeMap,
    fs::File,
    io::{Seek, SeekFrom},
};
use zip::write::SimpleFileOptions;

#[derive(Clone, Copy)]
struct Part {
    offset: u64,
    len: u64,
    dir: bool,
}
#[derive(Default)]
struct Index {
    names: Paths,

    parts: BTreeMap<String, Part>,
}
impl Index {
    /// `external` marks an uploaded import ZIP: its top-level `__MACOSX`
    /// metadata directory is dropped. Packing an existing world keeps every
    /// such directory; `.DS_Store` and `Thumbs.db` are ignored only as
    /// regular file names, never as directories or path components.
    fn add(&mut self, path: &str, part: Part, external: bool) -> Result<()> {
        let path = ce(paths::normalize(path, part.dir))?;
        ensure!(
            !path.split('/').any(paths::windows_alias),
            "ZIP 包含设备名或非法文件名"
        );
        if !part.dir
            && path
                .rsplit('/')
                .next()
                .is_some_and(|v| matches!(v, ".DS_Store" | "Thumbs.db"))
        {
            return Ok(());
        }
        if external && ((path == "__MACOSX" && part.dir) || path.starts_with("__MACOSX/")) {
            return Ok(());
        }
        ce(self.names.add_portable(&path, part.dir))?;
        let mut prefix = String::new();
        for (index, component) in path.split('/').enumerate() {
            if index > 0 {
                prefix.push('/');
            }
            prefix.push_str(component);
            if !prefix.eq(&path) {
                self.parts.entry(prefix.clone()).or_insert(Part {
                    dir: true,
                    len: 0,
                    offset: 0,
                });
            }
        }
        self.parts.insert(path, part);
        Ok(())
    }
}

pub(super) struct World {
    data: File,
    parts: BTreeMap<String, Part>,
    pub roles: Vec<String>,
    pub level: String,
    pub layout: String,
    manifest: Value,
    unpacked: u64,
    revisions: Vec<(String, String)>,
}
fn bytes(data: &mut File, p: Part, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        !p.dir && p.len <= limit as u64,
        "清单或 level.dat 无效或过大"
    );
    data.seek(SeekFrom::Start(p.offset))?;
    let mut b = vec![0; p.len as usize];
    data.read_exact(&mut b)?;
    Ok(b)
}

fn roots(index: &Index, bedrock: bool, canonical: bool) -> Result<Vec<(String, String)>> {
    let levels: Vec<_> = index
        .parts
        .iter()
        .filter_map(|(p, e)| {
            if e.dir {
                return None;
            }
            if p == "level.dat" {
                Some("")
            } else {
                p.strip_suffix("/level.dat")
            }
        })
        .collect();
    let main: Vec<_> = levels
        .iter()
        .copied()
        .filter(|x| bedrock || (!x.ends_with("_nether") && !x.ends_with("_the_end")))
        .collect();
    ensure!(
        main.len() == 1,
        "必须恰有一个主世界，不能混入独立世界或孤立维度"
    );
    let base = main[0];
    if canonical {
        ensure!(
            base == if bedrock { "worlds/world" } else { "world" },
            "规范包世界路径错误"
        );
    } else if let Some((parent, _)) = base.rsplit_once('/') {
        ensure!(
            !parent.contains('/')
                && (if bedrock {
                    parent == "worlds"
                } else {
                    levels.len() > 1
                }),
            "不支持的世界包装层级"
        );
    }
    let mut result = vec![(
        base.to_owned(),
        if bedrock {
            "worlds/world".into()
        } else {
            "world".into()
        },
    )];
    if !bedrock && !base.is_empty() {
        for suffix in ["_nether", "_the_end"] {
            let sibling = format!("{base}{suffix}");
            if levels.contains(&sibling.as_str()) {
                result.push((sibling, format!("world{suffix}")));
            }
        }
    }
    ensure!(
        result.len() == levels.len(),
        "分离维度名称不匹配或混入其他世界"
    );
    Ok(result)
}

impl World {
    pub fn same_content(&self, other: &Self) -> bool {
        self.manifest == other.manifest
    }
    pub fn decode(input: File, bedrock: bool, canonical: bool) -> Result<Self> {
        #[cfg(not(test))]
        let mut decoder = ce(decode::Decoder::start(
            input,
            crate::archive::Format::Zip,
            false,
        ))?;
        #[cfg(test)]
        let mut decoder = decode::zip_fixture(input)?;
        let mut data = tempfile::tempfile()?;
        let mut index = Index::default();
        let mut total = 0;
        while let Some(record) = ce(decoder.record())? {
            let part = Part {
                offset: total,
                len: record.len.context("缺少 ZIP 条目长度")?,
                dir: record.directory,
            };
            index.add(&record.path, part, !canonical)?;
            if !part.dir {
                ce(decoder.body(&mut data, &mut total, record.len))?;
            }
        }
        #[cfg(not(test))]
        ce(decoder.finish())?;
        Self::validate(index, data, bedrock, canonical, None)
    }
    pub fn snapshot(fs: &Fs, level: &str, targets: &[(String, String)]) -> Result<Self> {
        let mut data = tempfile::tempfile()?;
        let mut index = Index::default();
        let mut total = 0u64;
        let mut nodes = Vec::new();
        for (role, path) in targets {
            for n in ce(tree::snapshot(fs.access, fs.generation(), path, true))? {
                fs.check()?;
                let key = if n.relative.is_empty() {
                    role.clone()
                } else {
                    format!("{role}/{}", n.relative)
                };
                let dir = n.entry.kind == EntryKind::Directory;
                let len = if dir { 0 } else { n.entry.size };
                ensure!(len <= tree::MAX_BYTES - total, "世界大小超过 8 GiB");
                index.add(
                    &key,
                    Part {
                        offset: total,
                        len,
                        dir,
                    },
                    false,
                )?;
                if !dir && index.parts.contains_key(&key) {
                    ce(tree::copy_exact(
                        ce(tree::open(fs.access, fs.generation(), &n))?,
                        &mut data,
                        len,
                    ))?;
                    total += len;
                }
                nodes.push((n.path, n.entry.revision));
            }
        }
        let mut world = Self::validate(index, data, fs.req.bedrock(), false, Some(level))?;
        world.revisions = nodes;
        world.check_source(fs)?;
        Ok(world)
    }
    pub fn check_source(&self, fs: &Fs) -> Result<()> {
        for (path, revision) in &self.revisions {
            fs.check()?;
            ensure!(
                fs.stat(path)?.revision == *revision,
                "打包期间世界内容发生变化"
            );
        }
        Ok(())
    }
    pub fn release_data(&mut self) -> Result<()> {
        self.data.set_len(0)?;
        Ok(())
    }
    fn validate(
        mut index: Index,
        mut data: File,
        bedrock: bool,
        canonical: bool,
        source: Option<&str>,
    ) -> Result<Self> {
        let supplied = index
            .parts
            .remove("manifest.json")
            .map(|p| -> Result<Value> {
                Ok(serde_json::from_slice(&bytes(&mut data, p, 256 << 10)?)?)
            })
            .transpose()?;
        ensure!(!canonical || supplied.is_some(), "缺少规范 ZIP 清单");
        let roots = roots(&index, bedrock, supplied.is_some())?;
        let mut parts = BTreeMap::new();
        let mut names = Paths::default();
        ce(names.add("manifest.json", false))?;
        for (name, p) in index.parts {
            let mut matched = false;
            for (base, role) in &roots {
                if !base.is_empty()
                    && p.dir
                    && (base == &name || base.starts_with(&format!("{name}/")))
                {
                    matched = true;
                    break;
                }
                let relative = if base.is_empty() {
                    name.as_str()
                } else if let Some(s) = name.strip_prefix(&format!("{base}/")) {
                    s
                } else {
                    continue;
                };
                let top = relative.split('/').next().unwrap().to_ascii_lowercase();
                ensure!(
                    !matches!(
                        top.as_str(),
                        "server.properties"
                            | ".gsm-mc-saves"
                            | "plugins"
                            | "mods"
                            | "server.jar"
                            | "eula.txt"
                            | "bukkit.yml"
                            | "spigot.yml"
                            | "logs"
                    ) && (bedrock || top != "db"),
                    "世界中夹带服务端目录或跨版别内容"
                );
                // Only the world-root regular file lock is transient game
                // state; nested names such as datapacks/session.lock/ are data.
                if !p.dir && relative == "session.lock" {
                    matched = true;
                    break;
                }
                let key = format!("{role}/{relative}");
                ce(names.add(&key, p.dir))?;
                parts.insert(key, p);
                matched = true;
                break;
            }
            ensure!(matched, "世界外夹带无关条目 {name}");
        }
        if bedrock {
            ensure!(
                parts.get("worlds/world/db").is_some_and(|e| e.dir),
                "基岩世界缺少 db 目录"
            );
        }
        let layout = if bedrock {
            "bedrock"
        } else if roots.len() > 1 {
            "split"
        } else {
            "single"
        }
        .to_owned();
        let level = source
            .or_else(|| supplied.as_ref()?.get("originalLevel")?.as_str())
            .unwrap_or_else(|| {
                roots[0]
                    .0
                    .rsplit('/')
                    .next()
                    .filter(|x| !x.is_empty())
                    .unwrap_or("world")
            })
            .to_owned();
        properties::safe(&level)?;
        let mut details = Vec::new();
        let mut unpacked = 0;
        for (_, role) in &roots {
            let prefix = format!("{role}/");
            let level_part = parts
                .get(&format!("{prefix}level.dat"))
                .context("缺少 level.dat")?;
            nbt::validate(&bytes(&mut data, *level_part, nbt::MAX)?, bedrock)?;
            let mut hash = Sha256::new();
            let (mut files, mut size) = (0u64, 0u64);
            for (path, p) in &parts {
                let Some(rel) = path.strip_prefix(&prefix) else {
                    continue;
                };
                hash.update([p.dir as u8]);
                hash.update((rel.len() as u64).to_be_bytes());
                hash.update(rel.as_bytes());
                hash.update(p.len.to_be_bytes());
                if !p.dir {
                    files += 1;
                    size += p.len;
                    data.seek(SeekFrom::Start(p.offset))?;
                    ensure!(
                        io::copy(&mut (&mut data).take(p.len), &mut hash)? == p.len,
                        "世界内容截断"
                    );
                }
            }
            unpacked += size;
            details.push(json!({"role":role,"fileCount":files,"sizeBytes":size,"sha256":hex::encode(hash.finalize())}));
        }
        let manifest = json!({"formatVersion":1,"edition":if bedrock{"bedrock"}else{"java"},"layout":layout,"originalLevel":level,"roles":details});
        ensure!(
            supplied.is_none_or(|v| v == manifest),
            "ZIP 清单与世界版别、布局或摘要不符"
        );
        ensure!(
            unpacked + serde_json::to_vec(&manifest)?.len() as u64 <= tree::MAX_BYTES,
            "规范 ZIP 解压大小超过 8 GiB"
        );
        Ok(Self {
            data,
            parts,
            roles: roots.into_iter().map(|x| x.1).collect(),
            level,
            layout,
            manifest,
            unpacked,
            revisions: vec![],
        })
    }
    fn copy(&mut self, p: Part, mut writer: impl Write) -> Result<()> {
        self.data.seek(SeekFrom::Start(p.offset))?;
        ensure!(
            io::copy(&mut (&mut self.data).take(p.len), &mut writer)? == p.len,
            "世界临时文件截断"
        );
        Ok(())
    }
    pub fn encode(&mut self) -> Result<File> {
        let mut zip = zip::ZipWriter::new(Scratch::new()?);
        zip.start_file("manifest.json", SimpleFileOptions::default())?;
        serde_json::to_writer(&mut zip, &self.manifest)?;
        for (name, p) in self.parts.clone() {
            if p.dir {
                zip.add_directory(name, SimpleFileOptions::default())?;
            } else {
                zip.start_file(
                    name,
                    SimpleFileOptions::default().large_file(p.len >= u32::MAX as u64 - (32 << 20)),
                )?;
                self.copy(p, &mut zip)?;
            }
        }
        let mut out = zip.finish()?;
        ensure!(out.len() <= tree::MAX_BYTES, "规范 ZIP 超过 8 GiB");
        out.rewind()?;
        Ok(out.into_file())
    }
    pub fn stage(
        &mut self,
        fs: &Fs,
        role: &str,
        path: &str,
        reference: &str,
        before_publish: impl FnOnce(&DirectoryProof) -> Result<()>,
    ) -> Result<DirectoryProof> {
        let stage = fs.access.begin_directory(path, fs.generation())?;
        for (name, p) in self.parts.clone() {
            fs.check()?;
            if let Some(rel) = name.strip_prefix(&format!("{role}/")) {
                if p.dir {
                    stage.mkdir(rel)?;
                } else {
                    let mut w = stage.begin_write(rel)?;
                    self.copy(p, &mut w)?;
                    w.commit()?;
                }
            }
        }
        let proof = stage.proof()?;
        before_publish(&proof)?;
        stage
            .commit_inheriting(reference)
            .context("发布树权限对齐失败，请检查目标属主与文件执行器版本")?;
        #[cfg(test)]
        super::tests::interrupt_after_stage();
        Ok(proof)
    }
    #[cfg(test)]
    pub(super) fn has_part(&self, name: &str) -> bool {
        self.parts.contains_key(name)
    }
    pub fn save(&mut self, fs: &Fs, path: &str, id: Option<Uuid>, source: &str) -> Result<Value> {
        let zip = format!("{path}/world.zip");
        let mut input = self.encode()?;
        let mut writer = fs
            .access
            .begin_write(&zip, fs.generation(), WriteMode::CreateNew)?;
        io::copy(&mut input, &mut writer)?;
        let size = writer.commit()?.size;
        drop(input);
        let (file, sha) = fs.zip(&zip, None)?;
        let readback = Self::decode(file, fs.req.bedrock(), true)?;
        ensure!(readback.manifest == self.manifest, "规范包读回复核失败");
        self.check_source(fs)?;
        let guard = source == "switchGuard";
        let meta = json!({"schemaVersion":1,"saveId":id,"libraryId":fs.req.library_id,"sha256":sha,"sizeBytes":size,"unpackedBytes":self.unpacked,"edition":fs.req.edition,"layout":self.layout,"levelName":self.level,"originalLevel":self.level,"roles":self.roles,"source":source,"name":if guard{format!("切换保护 · {}",self.level)}else{fs.req.name.clone()},"note":if guard{""}else{&fs.req.note},"createdAt":chrono::Utc::now().to_rfc3339()});
        if id.is_some() {
            fs.write_json(&format!("{path}/meta.json"), &meta)?;
        }
        Ok(meta)
    }
}
