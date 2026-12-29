//! Ticket issuance and save publication share one short critical section.
//! No filesystem I/O is performed while holding the registry lock.
use super::*;
use std::sync::{Arc, Mutex};

struct Reference {
    root: DirectoryProof,
    paths: Vec<String>,
    exclusive: bool,
    live: Box<dyn Fn() -> bool + Send + Sync>,
}
static REFERENCES: Mutex<Vec<Reference>> = Mutex::new(Vec::new());

fn register(reference: Reference) -> Result<()> {
    let mut all = REFERENCES
        .lock()
        .map_err(|_| anyhow::anyhow!("存档引用锁不可用"))?;
    all.retain(|r| (r.live)());
    ensure!(
        !all.iter().any(|r| r.root == reference.root
            && (r.exclusive || reference.exclusive)
            && r.paths.iter().any(|p| reference.paths.contains(p))),
        "存档仍有传输票据或正在发布"
    );
    all.push(reference);
    Ok(())
}
#[doc(hidden)]
pub fn track_save_transfer(
    scope: &DirectoryBinding,
    path: &str,
    live: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<()> {
    let mut parts = path.split('/');
    let root = match parts.next() {
        Some(ROOT) => ROOT.to_owned(),
        Some(BACKUPS) => format!("{BACKUPS}/{}", parts.next().unwrap_or_default()),
        _ => return Ok(()),
    };
    if let (Some(kind), Some(id)) = (parts.next(), parts.next()) {
        register(Reference {
            root: scope.proof.clone(),
            paths: vec![format!("{root}/{kind}/{id}")],
            exclusive: false,
            live: Box::new(live),
        })?;
    }
    Ok(())
}
pub(super) fn reserve(scope: &DirectoryBinding, paths: Vec<String>) -> Result<Arc<()>> {
    let token = Arc::new(());
    let weak = Arc::downgrade(&token);
    register(Reference {
        root: scope.proof.clone(),
        paths,
        exclusive: true,
        live: Box::new(move || weak.strong_count() != 0),
    })?;
    Ok(token)
}
