//! 可选的实例发布回调。不参与路径解析，不把插件策略传到宿主执行器。
use crate::DirectoryBinding;
use std::{
    io,
    sync::{Arc, Mutex},
};

pub enum Change<'a> {
    Write(&'a str),
    CreateDirectory(&'a str),
    Move(&'a str, &'a str),
    Delete(&'a str),
    Tree {
        target: &'a str,
        child: Option<&'a str>,
        files: &'a [(String, u64)],
    },
}

pub trait Publication: Send + Sync + std::panic::RefUnwindSafe {
    fn check(&self, scope: &DirectoryBinding) -> io::Result<()>;
    fn publish(
        &self,
        scope: &DirectoryBinding,
        change: Change<'_>,
        apply: &mut dyn FnMut() -> io::Result<Option<u64>>,
    ) -> io::Result<()>;
}

#[derive(Clone, Default)]
pub(super) struct Observer {
    pub(super) callback: Option<Arc<dyn Publication>>,
    pub(super) scope: Option<Arc<DirectoryBinding>>,
}

impl Observer {
    pub(super) fn active(&self) -> bool {
        self.callback.is_some() && self.scope.is_some()
    }
    pub(super) fn check(&self) -> io::Result<()> {
        if let (Some(callback), Some(scope)) = (&self.callback, &self.scope) {
            callback.check(scope)?;
        }
        Ok(())
    }
    pub(super) fn run<T>(
        &self,
        change: Change<'_>,
        apply: impl FnOnce() -> io::Result<T>,
        size: impl FnOnce(&T) -> Option<u64>,
    ) -> io::Result<T> {
        let (Some(callback), Some(scope)) = (&self.callback, &self.scope) else {
            return apply();
        };
        let mut call = Some((apply, size));
        let mut result = None;
        callback.publish(scope, change, &mut || {
            let (apply, size) = call
                .take()
                .ok_or_else(|| io::Error::other("不可重复发布"))?;
            let value = apply()?;
            let bytes = size(&value);
            result = Some(value);
            Ok(bytes)
        })?;
        result.ok_or_else(|| io::Error::other("尚未执行发布"))
    }
    pub(super) fn mutate(
        &self,
        change: Change<'_>,
        apply: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        self.run(change, apply, |_| None)
    }
}

pub(super) type Staged = Arc<Mutex<Vec<(String, u64)>>>;
pub(super) enum Destination {
    Direct(Observer, String),
    Staged(Staged, String),
}
