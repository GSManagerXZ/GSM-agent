use super::super::file_acl::{self, Acl, Directory, Object, Peer};
use super::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
struct Managed {
    path: PathBuf,
    object: Object,
    original: Acl,
    users: BTreeMap<u32, BTreeSet<String>>,
    #[serde(default)]
    root_users: BTreeMap<u32, BTreeSet<String>>,
}

impl Managed {
    fn applied(&self) -> Result<Acl> {
        self.original.with_permissions(self.users.keys().map(|uid| {
            (
                *uid,
                if self
                    .root_users
                    .get(uid)
                    .is_some_and(|nodes| !nodes.is_empty())
                {
                    7
                } else {
                    1
                },
            )
        }))
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct Change {
    path: PathBuf,
    object: Object,
    before: Acl,
    after: Acl,
}

impl Change {
    fn open(&self) -> Result<Directory> {
        let dir = Directory::open(&self.path)?;
        ensure!(
            dir.object == self.object,
            "目录 {} 已被替换，不修改其 ACL；请核对原目录后重试",
            self.path.display()
        );
        Ok(dir)
    }
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct Ledger {
    managed: Vec<Managed>,
    pending: Option<Pending>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Pending {
    node: String,
    previous_generation: Option<String>,
    next_generation: Option<String>,
    managed: Vec<Managed>,
    changes: Vec<Change>,
}

fn ledger_path() -> PathBuf {
    Path::new(CONFIG).join("traversal-acls.json")
}

fn save(path: &Path, ledger: &Ledger) -> Result<()> {
    if ledger.pending.is_none() && ledger.managed.is_empty() {
        return remove(path).context("无法清理已无自管条目的 ACL 记录");
    }
    file_content(path, &serde_json::to_vec(ledger)?, 0o600).context("无法保存文件授权的 ACL 记录")
}

pub(super) fn recover() -> Result<()> {
    let path = ledger_path();
    if !Path::new(CONFIG).try_exists()? || !optional_protected(&path)? {
        return Ok(());
    }
    let mut ledger: Ledger = crate::state::read(&path)?.context("遍历 ACL 记录不可读")?;
    if let Some(pending) = ledger.pending.take() {
        let current = installed(&pending.node)?;
        let generation = current.as_ref().map(|run| &run.grant.generation);
        let registered = root(&pending.node)?.is_some();
        let published = pending.previous_generation != pending.next_generation
            && generation == pending.next_generation.as_ref()
            && registered == pending.next_generation.is_some();
        if published {
            for change in &pending.changes {
                let dir = change.open()?;
                ensure!(
                    dir.snapshot()? == change.after,
                    "目录 {} 的 ACL 与上次提交不符，未覆盖；请核对后重试",
                    dir.path.display()
                );
            }
            ledger.managed = pending.managed;
        } else {
            ensure!(
                !registered || generation == pending.previous_generation.as_ref(),
                "上次处理的文件授权代次已被外部更改；未修改 ACL"
            );
            let changes = pending
                .changes
                .iter()
                .map(|change| Ok((change, change.open()?)))
                .collect::<Result<Vec<_>>>()?;
            restore(changes.iter().map(|(change, dir)| (*change, dir)))
                .context("无法恢复上次中断的遍历 ACL 操作")?;
        }
        save(&path, &ledger)?;
    }
    Ok(())
}

pub(super) fn open_chain(root: &Path) -> Result<Vec<Directory>> {
    use std::path::Component;
    let mut path = root.components();
    ensure!(
        path.next() == Some(Component::RootDir),
        "授权根不是宿主绝对路径"
    );
    let mut dirs = vec![Directory::open(Path::new("/"))?];
    // 逐级从已核对的父句柄打开，防止并发换目录时混入另一棵树的祖先。
    for name in path {
        let Component::Normal(name) = name else {
            bail!("授权根不是规范路径")
        };
        dirs.push(dirs.last().unwrap().child(name)?);
    }
    Ok(dirs)
}

fn chain(runtime: &Runtime) -> Result<Vec<Directory>> {
    let dirs = open_chain(&runtime.grant.root)?;
    let root = dirs.last().unwrap();
    ensure!(
        (root.object.dev, root.object.ino) == (runtime.dev, runtime.ino),
        "授权根 {} 已被替换，请核对原目录",
        root.path.display()
    );
    Ok(dirs)
}

fn other_consumers(node: &str, uid: u32) -> Result<Vec<(String, Vec<Directory>)>> {
    let mut output = Vec::new();
    for entry in fs::read_dir(PAYLOAD)? {
        let name = entry?.file_name();
        let Some(id) = name.to_str() else {
            continue;
        };
        if id == node || !simple_id(id).is_ok_and(|simple| simple == id) {
            continue;
        }
        if let Some(runtime) = installed(id)?.filter(|run| run.peer_uid == uid) {
            // 未经新版修复的既有授权也可能已共享这项权限。
            output.push((id.to_owned(), chain(&runtime)?));
        }
    }
    Ok(output)
}

fn plan(
    managed: &[Managed],
    node: &str,
    next: Option<(&Runtime, &Peer)>,
    consumers: impl Fn(&str, u32) -> Result<Vec<(String, Vec<Directory>)>>,
) -> Result<Vec<Managed>> {
    let mut proposed = managed.to_vec();
    for item in &mut proposed {
        for owners in item.root_users.values_mut() {
            owners.remove(node);
        }
        item.root_users.retain(|_, owners| !owners.is_empty());
    }
    let mut retained = Vec::new();
    if let Some((runtime, peer)) = next {
        ensure!(
            (runtime.peer_uid, runtime.peer_gid) == (peer.uid, peer.gid) && peer.uid != 0,
            "目录遍历核验身份与节点授权不一致"
        );
        for dir in chain(runtime)? {
            let is_root = dir.path == runtime.grant.root;
            let acl = dir.snapshot()?;
            if let Some(item) = proposed.iter_mut().find(|item| item.object == dir.object) {
                let previous = managed
                    .iter()
                    .find(|old| old.object == item.object)
                    .expect("现有 ACL 台账");
                ensure!(
                    acl == previous.applied()?,
                    "目录 {} 的自管 ACL 已被外部修改；未覆盖，请核对后重试",
                    dir.path.display()
                );
                if item.users.contains_key(&peer.uid)
                    || item.original.needs_grant(&dir.object, peer)?
                    || is_root
                        && item
                            .original
                            .needs_root_grant(&dir.object, peer)
                            .with_context(|| {
                                format!("无法为 {} 补齐遍历权限", dir.path.display())
                            })?
                {
                    item.users
                        .entry(peer.uid)
                        .or_default()
                        .insert(node.to_owned());
                    if is_root && item.original.needs_root_grant(&dir.object, peer)? {
                        item.root_users
                            .entry(peer.uid)
                            .or_default()
                            .insert(node.to_owned());
                    }
                    item.path = dir.path;
                    retained.push((item.object.clone(), peer.uid));
                }
            } else if (if is_root {
                acl.needs_root_grant(&dir.object, peer)
            } else {
                acl.needs_grant(&dir.object, peer)
            })
            .with_context(|| format!("无法为 {} 补齐遍历权限", dir.path.display()))?
            {
                retained.push((dir.object.clone(), peer.uid));
                proposed.push(Managed {
                    path: dir.path,
                    object: dir.object,
                    original: acl,
                    users: BTreeMap::from([(peer.uid, BTreeSet::from([node.to_owned()]))]),
                    root_users: if is_root {
                        BTreeMap::from([(peer.uid, BTreeSet::from([node.to_owned()]))])
                    } else {
                        BTreeMap::new()
                    },
                });
            }
        }
    }
    let mut checked = BTreeMap::new();
    for item in &mut proposed {
        for (&uid, owners) in &mut item.users {
            if retained
                .iter()
                .any(|entry| entry.0 == item.object && entry.1 == uid)
                || !owners.remove(node)
                || !owners.is_empty()
            {
                continue;
            }
            if let std::collections::btree_map::Entry::Vacant(slot) = checked.entry(uid) {
                slot.insert(consumers(node, uid)?);
            }
            for (owner, dirs) in &checked[&uid] {
                if let Some(dir) = dirs.iter().find(|dir| dir.object == item.object) {
                    owners.insert(owner.clone());
                    item.path = dir.path.clone();
                }
            }
        }
        item.users.retain(|_, owners| !owners.is_empty());
        item.root_users.retain(|uid, owners| {
            if let Some(allowed) = item.users.get(uid) {
                owners.retain(|owner| allowed.contains(owner));
            } else {
                owners.clear();
            }
            !owners.is_empty()
        });
    }
    proposed.retain(|item| !item.users.is_empty());
    Ok(proposed)
}

fn changes(before: &[Managed], after: &[Managed]) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for item in after {
        let before = before
            .iter()
            .find(|prev| prev.object == item.object)
            .map(Managed::applied)
            .transpose()?
            .unwrap_or_else(|| item.original.clone());
        let after = item
            .applied()
            .with_context(|| format!("无法为 {} 安全补齐遍历权限", item.path.display()))?;
        if before != after {
            changes.push(Change {
                path: item.path.clone(),
                object: item.object.clone(),
                before,
                after,
            });
        }
    }
    for item in before.iter().rev() {
        if !after.iter().any(|next| next.object == item.object) {
            changes.push(Change {
                path: item.path.clone(),
                object: item.object.clone(),
                before: item.applied()?,
                after: item.original.clone(),
            });
        }
    }
    Ok(changes)
}

fn restore<'a>(
    changes: impl DoubleEndedIterator<Item = (&'a Change, &'a Directory)>,
) -> Result<()> {
    let errors: Vec<_> = changes
        .rev()
        .filter_map(|(change, dir)| dir.switch(&change.after, &change.before).err())
        .map(|error| format!("{error:#}"))
        .collect();
    ensure!(errors.is_empty(), "{}", errors.join("；"));
    Ok(())
}

pub(super) fn reconcile(
    node: &str,
    previous: Option<&Runtime>,
    next: Option<(&Runtime, &Peer)>,
    apply: impl FnOnce() -> Result<()>,
) -> Result<()> {
    transaction(&ledger_path(), node, previous, next, other_consumers, apply)
}

fn transaction(
    path: &Path,
    node: &str,
    previous: Option<&Runtime>,
    next: Option<(&Runtime, &Peer)>,
    consumers: impl Fn(&str, u32) -> Result<Vec<(String, Vec<Directory>)>>,
    apply: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let mut ledger = if path.parent().is_some_and(Path::exists) && optional_protected(path)? {
        crate::state::read::<Ledger>(path)?.context("遍历 ACL 记录不可读")?
    } else {
        Ledger::default()
    };
    ensure!(
        ledger.pending.is_none(),
        "存在尚未恢复的文件授权 ACL 操作；请重开管理入口后重试"
    );
    let managed = plan(&ledger.managed, node, next, consumers)?;
    let verify = || -> Result<()> {
        if let Some((runtime, peer)) = next {
            file_acl::verify(&runtime.grant.root, (runtime.dev, runtime.ino), peer)?;
        }
        Ok(())
    };
    if ledger.managed == managed {
        verify()?;
        return apply();
    }
    let pending = Pending {
        node: node.to_owned(),
        previous_generation: previous.map(|run| run.grant.generation.clone()),
        next_generation: next.map(|(run, _)| run.grant.generation.clone()),
        changes: changes(&ledger.managed, &managed)?,
        managed,
    };
    let dirs = pending
        .changes
        .iter()
        .map(|change| {
            let dir = change.open()?;
            ensure!(
                dir.snapshot()? == change.before,
                "目录 {} 的 ACL 与安装器记录不符，未覆盖；请核对后重试",
                dir.path.display()
            );
            Ok(dir)
        })
        .collect::<Result<Vec<_>>>()?;
    ledger.pending = Some(pending);
    save(path, &ledger)?;
    let pending = ledger.pending.take().unwrap();
    let mut attempted = 0;
    let result = (|| -> Result<()> {
        for (change, dir) in pending.changes.iter().zip(&dirs) {
            ensure!(
                dir.snapshot()? == change.before,
                "目录 {} 的 ACL 在应用前被外部修改；未覆盖",
                dir.path.display()
            );
            attempted += 1;
            dir.switch(&change.before, &change.after)?;
        }
        verify()?;
        apply()
    })();
    if let Err(error) = result {
        let rolled_back = restore(pending.changes[..attempted].iter().zip(&dirs))
            .and_then(|()| save(path, &ledger));
        return match rolled_back {
            Ok(()) => Err(error).context("已回退本次遍历 ACL 变更"),
            Err(restore) => Err(error).context(format!(
                "ACL 恢复未完成：{restore:#}；已保留记录，请核对后重试"
            )),
        };
    }
    ledger.managed = pending.managed;
    save(path, &ledger).context("授权操作完成，但未确认 ACL 记录提交；请重开入口核对")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    const FIRST: &str = "11111111111111111111111111111111";
    const SECOND: &str = "22222222222222222222222222222222";

    fn runtime(path: &Path, peer: &Peer, generation: &str) -> Result<Runtime> {
        let meta = fs::metadata(path)?;
        Ok(Runtime {
            grant: Grant {
                socket: PathBuf::new(),
                executor_uid: 0,
                generation: generation.to_owned(),
                root: path.to_owned(),
            },
            dev: meta.dev(),
            ino: meta.ino(),
            peer_uid: peer.uid,
            peer_gid: peer.gid,
            run_uid: 0,
            run_gid: 0,
        })
    }

    fn exercise(action: impl FnOnce(&Path, &Path, &Peer) -> Result<()>) -> Result<()> {
        // 真实内核 ACL 和降权，仅使用临时目录、不注册服务或修改已有授权。
        ensure!(is_admin()?, "此隔离 ACL 回归需要 root，请以 root 重跑");
        let temp = tempfile::tempdir_in("/tmp")?;
        let root = temp.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o755))?;
        // 账本必须在 root 保护的路径；在 /tmp 中以已创建目录句柄开展各项测试时，
        // 不绕开正式账本验证，改用可写且受 root 保护的构建工作区。
        let parent = fs::canonicalize(std::env::current_dir()?)?;
        let ledger_dir = tempfile::tempdir_in(parent)?;
        let ledger = ledger_dir.path().join("ledger.json");
        let peer = Peer {
            uid: 65534,
            gid: 65534,
            supplementary: vec![],
        };
        action(&ledger, root, &peer)
    }

    fn mkdir(path: &Path) -> Result<()> {
        fs::DirBuilder::new().mode(0o700).create(path)?;
        Ok(())
    }

    fn no_others(_: &str, _: u32) -> Result<Vec<(String, Vec<Directory>)>> {
        Ok(vec![])
    }

    #[test]
    #[ignore = "需要 root 和支持 POSIX ACL 的隔离 Linux 构建目录"]
    fn lifecycle_preserves_shared_ancestors_and_repairs_without_publish() -> Result<()> {
        exercise(|ledger, root, peer| {
            let common = root.join("private");
            let old = common.join("old");
            let new = common.join("new");
            let sibling = common.join("sibling");
            for path in [&common, &old, &new, &sibling] {
                mkdir(path)?;
            }
            let old_run = runtime(&old, peer, "old")?;
            let new_run = runtime(&new, peer, "new")?;
            let sibling_run = runtime(&sibling, peer, "sibling")?;
            let check = |run: &Runtime| file_acl::verify(&run.grant.root, (run.dev, run.ino), peer);
            let snapshot = |path: &Path| -> Result<Acl> { Directory::open(path)?.snapshot() };
            let initial = snapshot(&common)?;
            assert!(check(&old_run).is_err());
            let publishing = Cell::new(0);
            transaction(
                ledger,
                FIRST,
                None,
                Some((&old_run, peer)),
                no_others,
                || {
                    publishing.set(1);
                    Ok(())
                },
            )?;
            check(&old_run)?;
            let changed = snapshot(&common)?;
            assert_ne!(changed, initial);
            assert_eq!(fs::metadata(&common)?.mode() & 0o777, 0o710);
            assert_eq!(fs::metadata(&old)?.mode() & 0o777, 0o770);
            let idempotent = fs::read(ledger)?;
            transaction(
                ledger,
                FIRST,
                Some(&old_run),
                Some((&old_run, peer)),
                no_others,
                || Ok(()),
            )?;
            assert_eq!(idempotent, fs::read(ledger)?);
            assert_eq!(publishing.get(), 1);
            transaction(
                ledger,
                FIRST,
                Some(&old_run),
                Some((&new_run, peer)),
                no_others,
                || Ok(()),
            )?;
            check(&new_run)?;
            assert!(check(&old_run).is_err());
            assert_eq!(snapshot(&common)?, changed);
            assert_eq!(fs::metadata(&old)?.mode() & 0o777, 0o700);
            transaction(
                ledger,
                FIRST,
                Some(&new_run),
                None,
                |_, _| Ok(vec![(SECOND.to_owned(), chain(&sibling_run)?)]),
                || Ok(()),
            )?;
            assert_eq!(snapshot(&common)?, changed);
            assert_eq!(fs::metadata(&new)?.mode() & 0o777, 0o700);
            transaction(ledger, SECOND, Some(&sibling_run), None, no_others, || {
                Ok(())
            })?;
            assert_eq!(snapshot(&common)?, initial);
            assert_eq!(fs::metadata(&common)?.mode() & 0o777, 0o700);
            assert!(!ledger.exists());
            assert!(sibling.exists());
            Ok(())
        })
    }

    #[test]
    #[ignore = "需要 root 和支持 POSIX ACL 的隔离 Linux 构建目录"]
    fn legacy_repair_rolls_back_and_refuses_admin_edits_or_path_reuse() -> Result<()> {
        exercise(|ledger, root, peer| {
            let path = root.join("app");
            mkdir(&path)?;
            let run = runtime(&path, peer, "legacy")?;
            let snapshot = |path: &Path| -> Result<Acl> { Directory::open(path)?.snapshot() };
            let initial = snapshot(&path)?;
            let run_repair = || {
                transaction(
                    ledger,
                    FIRST,
                    Some(&run),
                    Some((&run, peer)),
                    no_others,
                    || Ok(()),
                )
            };
            assert!(
                transaction(
                    ledger,
                    FIRST,
                    Some(&run),
                    Some((&run, peer)),
                    no_others,
                    || bail!("模拟授权发布失败")
                )
                .is_err()
            );
            assert_eq!(snapshot(&path)?, initial);
            run_repair()?;
            let admin = snapshot(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
            let edited = snapshot(&path)?;
            assert_ne!(admin, edited);
            assert!(run_repair().is_err());
            assert!(transaction(ledger, FIRST, Some(&run), None, no_others, || Ok(())).is_err());
            assert_eq!(snapshot(&path)?, edited);
            let original = root.join("original");
            fs::rename(&path, &original)?;
            std::os::unix::fs::symlink(&original, &path)?;
            assert!(run_repair().is_err());
            assert!(transaction(ledger, FIRST, Some(&run), None, no_others, || Ok(())).is_err());
            assert_eq!(snapshot(&original)?, edited);
            fs::remove_file(&path)?;
            mkdir(&path)?;
            assert!(run_repair().is_err());
            assert!(transaction(ledger, FIRST, Some(&run), None, no_others, || Ok(())).is_err());
            assert_eq!(snapshot(&path)?, initial);
            assert_eq!(snapshot(&root.join("original"))?, edited);
            Ok(())
        })
    }

    #[test]
    #[ignore = "需要 root 和支持 POSIX ACL 的隔离 Linux 构建目录"]
    fn legacy_traversal_upgrades_shared_root_and_only_last_owner_restores() -> Result<()> {
        exercise(|ledger, root, peer| {
            let path = root.join("shared");
            mkdir(&path)?;
            let run = runtime(&path, peer, "one")?;
            let directory = Directory::open(&path)?;
            let original = directory.snapshot()?;
            let legacy = Managed {
                path: path.clone(),
                object: directory.object.clone(),
                original: original.clone(),
                users: BTreeMap::from([(peer.uid, BTreeSet::from([FIRST.to_owned()]))]),
                root_users: BTreeMap::new(),
            };
            directory.switch(&original, &legacy.applied()?)?;
            save(
                ledger,
                &Ledger {
                    managed: vec![legacy],
                    pending: None,
                },
            )?;
            transaction(
                ledger,
                FIRST,
                Some(&run),
                Some((&run, peer)),
                no_others,
                || Ok(()),
            )?;
            file_acl::verify(&path, (run.dev, run.ino), peer)?;
            transaction(ledger, SECOND, None, Some((&run, peer)), no_others, || {
                Ok(())
            })?;
            transaction(ledger, FIRST, Some(&run), None, no_others, || Ok(()))?;
            file_acl::verify(&path, (run.dev, run.ino), peer)?;
            transaction(ledger, SECOND, Some(&run), None, no_others, || Ok(()))?;
            assert_eq!(directory.snapshot()?, original);
            assert!(!ledger.exists());
            Ok(())
        })
    }
}
