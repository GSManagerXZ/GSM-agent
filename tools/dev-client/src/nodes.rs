use std::sync::Arc;

use gsm_node_api::AccessInfo;
use gsm_runtime_log::Log;
use serde::Serialize;
use tokio::{sync::Mutex, task::JoinHandle};
use uuid::Uuid;

use crate::{
    imports::{Imports, ManualNode, SavedNode, contains_credential, valid_filename, valid_name},
    rpc::{Methods, Reply},
    session::{Session, Snapshot, Source},
};

#[derive(Clone)]
pub struct Nodes(Arc<Registry>);

struct Registry {
    imports: Imports,
    log: Log,
    methods: Methods,
    entries: Mutex<Vec<Node>>,
}

struct Node {
    // 浏览器只能使用本次进程生成的路由标识；持久记录的标识不对网页开放。
    route_id: Uuid,
    name: String,
    saved: Option<Saved>,
    session: Session,
    probe: JoinHandle<()>,
}

struct Saved {
    id: Uuid,
    file: Option<String>,
}

impl Saved {
    fn source(&self, imports: Imports) -> Source {
        match &self.file {
            Some(file) => Source::Imported(imports, file.clone()),
            None => Source::Manual(imports, self.id),
        }
    }
}

impl Node {
    fn new(name: String, saved: Option<Saved>, session: Session) -> Self {
        let probe = tokio::spawn({
            let session = session.clone();
            async move { session.probe_loop().await }
        });
        Self {
            route_id: Uuid::new_v4(),
            name,
            saved,
            session,
            probe,
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        self.probe.abort();
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    id: String,
    name: String,
    connected: bool,
    removable: bool,
}

impl Nodes {
    pub async fn open(source: Option<Source>, imports: Imports, log: Log) -> Result<Self, String> {
        let methods = Methods::new()?;
        let mut entries = Vec::new();
        if let Some(source) = source {
            let primary = Session::with_methods(source, methods.clone(), log.clone(), None);
            entries.push(Node::new("启动节点".into(), None, primary));
        }
        let saved = blocking({
            let imports = imports.clone();
            move || {
                imports.initialize()?;
                let imported = imports.load();
                let manual = imports.load_manual();
                Ok((imported, manual))
            }
        })
        .await;
        match saved {
            Ok((imported, manual)) => {
                let mut restore = |name: String, expected: String, saved: Saved| {
                    let session = Session::with_methods(
                        saved.source(imports.clone()),
                        methods.clone(),
                        log.clone(),
                        Some(expected),
                    );
                    entries.push(Node::new(name, Some(saved), session));
                };
                match imported {
                    Ok(imported) => {
                        for item in imported {
                            match item {
                                Ok((id, spec))
                                    if valid_name(&spec.name)
                                        && valid_filename(&spec.file)
                                        && !spec.expected_node.is_empty() =>
                                {
                                    restore(
                                        spec.name,
                                        spec.expected_node,
                                        Saved {
                                            id,
                                            file: Some(spec.file),
                                        },
                                    );
                                }
                                _ => log.warn("跳过无效的导入节点记录；未改写文件"),
                            }
                        }
                    }
                    Err(_) => log.warn("无法读取导入节点记录；请检查专用导入目录和权限"),
                }
                match manual {
                    Ok(manual) => {
                        for item in manual {
                            match item {
                                Ok((id, spec))
                                    if valid_name(&spec.name)
                                        && valid_manual_size(&spec.access)
                                        && !contains_credential(&spec.name, &spec.access)
                                        && !spec.expected_node.is_empty() =>
                                {
                                    restore(
                                        spec.name,
                                        spec.expected_node,
                                        Saved { id, file: None },
                                    );
                                }
                                _ => log.warn("跳过无效或权限不安全的手填节点记录；未改写文件"),
                            }
                        }
                    }
                    Err(_) => log.warn("无法读取手填节点记录；请检查专用凭据目录是否私有"),
                }
                entries.sort_by(|a, b| {
                    a.saved
                        .is_some()
                        .cmp(&b.saved.is_some())
                        .then_with(|| a.name.cmp(&b.name))
                });
            }
            Err(_) => log.warn("无法读取客户端的已保存节点；请检查专用导入目录和权限"),
        }
        Ok(Self(Arc::new(Registry {
            imports,
            log,
            methods,
            entries: Mutex::new(entries),
        })))
    }

    pub fn methods(&self) -> &Methods {
        &self.0.methods
    }

    pub fn import_directory(&self) -> String {
        self.0.imports.directory().display().to_string()
    }

    pub async fn available(&self) -> Result<Vec<String>, &'static str> {
        let imports = self.0.imports.clone();
        blocking(move || imports.available())
            .await
            .map_err(|_| "无法读取导入目录；请在运行客户端的机器上创建专用目录并检查权限")
    }

    pub async fn list(&self, selected: Option<Uuid>) -> (Vec<Summary>, Option<Snapshot>) {
        let entries = self.0.entries.lock().await;
        let mut summaries = Vec::with_capacity(entries.len());
        let mut current = None;
        for entry in entries.iter() {
            let snapshot = entry.session.snapshot().await;
            summaries.push(Summary {
                id: entry.route_id.to_string(),
                name: entry.name.clone(),
                connected: snapshot.connected(),
                removable: entry.saved.is_some(),
            });
            if (entry.saved.is_none() && selected.is_none()) || selected == Some(entry.route_id) {
                current = Some(snapshot);
            }
        }
        (summaries, current)
    }

    pub async fn session(&self, id: Uuid) -> Option<Session> {
        self.0
            .entries
            .lock()
            .await
            .iter()
            .find(|entry| entry.route_id == id)
            .map(|entry| entry.session.clone())
    }

    pub async fn import(&self, name: String, file: String) -> Result<(), Reply> {
        if !valid_name(&name) || !valid_filename(&file) {
            return Err(Reply::local(
                "请输入 1–80 字的显示名称，并选择导入目录里的 JSON 文件名",
            ));
        }
        let access = blocking({
            let (imports, file) = (self.0.imports.clone(), file.clone());
            move || imports.access(&file)
        })
        .await
        .map_err(|_| {
            Reply::local("无法读取接入信息；请选择专用目录里的普通 JSON 导出文件并检查权限")
        })?;
        if contains_credential(&name, &access) || contains_credential(&file, &access) {
            return Err(Reply::local("显示名称和文件名不能包含节点凭据"));
        }
        self.add(name, Some(file), access).await
    }

    pub async fn manual(&self, name: String, access: AccessInfo) -> Result<(), Reply> {
        if !valid_name(&name) {
            return Err(Reply::local("请输入 1–80 字的显示名称"));
        }
        if !valid_manual_size(&access) {
            return Err(Reply::local(
                "HTTPS 地址不得超过 2048 字节，证书指纹须为 64 位十六进制，令牌不得超过 4096 字节",
            ));
        }
        if contains_credential(&name, &access) {
            return Err(Reply::local("显示名称不能包含节点凭据"));
        }
        self.add(name, None, access).await
    }

    async fn add(
        &self,
        name: String,
        file: Option<String>,
        access: AccessInfo,
    ) -> Result<(), Reply> {
        // 校验并认证后才登记；试连不执行任何业务调用。
        let saved = Saved {
            id: Uuid::new_v4(),
            file,
        };
        let session = Session::with_methods(
            saved.source(self.0.imports.clone()),
            self.0.methods.clone(),
            self.0.log.clone(),
            None,
        );
        let manual_access = saved.file.is_none().then(|| access.clone());
        let snapshot = session.refresh_with_access(access).await;
        if !snapshot.connected() {
            return Err(snapshot
                .problem()
                .cloned()
                .unwrap_or_else(|| Reply::local("未通过节点接入验证")));
        }
        let expected_node = session
            .expected_node()
            .await
            .ok_or_else(|| Reply::local("未取得节点标识"))?;
        let registry = self.clone();
        // HTTP 回执中断也要使磁盘与内存一起提交；浏览器随后用列表核对。
        tokio::spawn(async move {
            registry
                .commit_add(name, saved, expected_node, manual_access, session)
                .await
        })
        .await
        .map_err(|_| Reply::local("节点保存未取得结果；请先核对列表"))?
    }

    async fn commit_add(
        &self,
        name: String,
        saved: Saved,
        expected_node: String,
        manual_access: Option<AccessInfo>,
        session: Session,
    ) -> Result<(), Reply> {
        let mut entries = self.0.entries.lock().await;
        for entry in entries.iter() {
            if entry.name.eq_ignore_ascii_case(&name) {
                return Err(Reply::local("显示名称已使用，请提供不同名称以便区分节点"));
            }
            let existing_file = entry.saved.as_ref().and_then(|saved| saved.file.as_deref());
            if existing_file
                .zip(saved.file.as_deref())
                .is_some_and(|(a, b)| filenames_equal(a, b))
                || entry.session.expected_node().await.as_deref() == Some(&expected_node)
            {
                return Err(Reply::local("该节点或接入文件已经在列表中"));
            }
        }
        let manual = saved.file.is_none();
        blocking({
            let imports = self.0.imports.clone();
            let (id, file, name) = (saved.id, saved.file.clone(), name.clone());
            move || match (file, manual_access) {
                (Some(file), None) => imports.save(
                    id,
                    &SavedNode {
                        name,
                        file,
                        expected_node,
                    },
                ),
                (None, Some(access)) => imports.save_manual(
                    id,
                    &ManualNode {
                        name,
                        expected_node,
                        access,
                    },
                ),
                _ => Err(std::io::ErrorKind::InvalidInput.into()),
            }
        })
        .await
        .map_err(|_| {
            Reply::local(if manual {
                "未能私有保存接入信息；请检查客户端专用目录的权限和可用空间后重试"
            } else {
                "未能保存节点引用；请检查导入目录写权限后重试"
            })
        })?;
        entries.push(Node::new(name, Some(saved), session));
        Ok(())
    }

    pub async fn remove(&self, id: Uuid) -> Result<(), Reply> {
        let registry = self.clone();
        tokio::spawn(async move { registry.commit_remove(id).await })
            .await
            .map_err(|_| Reply::local("节点移除未取得结果；请先核对列表"))?
    }

    async fn commit_remove(&self, id: Uuid) -> Result<(), Reply> {
        let mut entries = self.0.entries.lock().await;
        let index = entries
            .iter()
            .position(|entry| entry.route_id == id)
            .ok_or_else(missing_node)?;
        let saved = entries[index]
            .saved
            .as_ref()
            .ok_or_else(|| Reply::local("启动节点由命令行或终端输入指定，不能在网页移除"))?;
        let (persisted_id, manual) = (saved.id, saved.file.is_none());
        let imports = self.0.imports.clone();
        blocking(move || imports.remove(persisted_id, manual))
            .await
            .map_err(|_| Reply::local("未能删除已保存的节点记录；请检查目录写权限后重试"))?;
        entries.remove(index);
        Ok(())
    }
}

pub fn missing_node() -> Reply {
    Reply::local("目标节点已删除、未选中或来自过期页面；未发送，请重新选择节点")
}

fn valid_manual_size(access: &AccessInfo) -> bool {
    access.endpoint.len() <= 2048
        && access.token.len() <= 4096
        && access
            .fingerprint
            .as_deref()
            .is_none_or(|pin| pin.len() == 64 && pin.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn filenames_equal(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> std::io::Result<T> + Send + 'static,
) -> std::io::Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(std::io::Error::other)?
}
