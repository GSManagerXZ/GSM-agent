use crate::{HookFuture, Hooks, ReloadHook, reload::Publish};
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, RwLock},
};
use tokio::sync::Semaphore;

pub const CONFIG_PATH_ENV: &str = "GSM_PLUGIN_CONFIG_PATH";
pub const MAX_CONFIG_BYTES: usize = 256 * 1024;

type ConfigFuture = Pin<Box<dyn Future<Output = Result<Option<ReloadHook>>> + Send>>;
pub(crate) type ConfigSetup = Box<dyn FnOnce(Option<ReloadHook>) -> ConfigFuture + Send>;
type Validator<T> = Arc<dyn Fn(&T) -> Result<()> + Send + Sync>;
type Callback<T> = Arc<dyn Fn(Arc<T>, Arc<T>) -> HookFuture + Send + Sync>;

/// 动作和生命周期钩子共享同一份配置；已取得的快照不受后续发布影响。
pub struct PluginConfig<T> {
    default: Arc<T>,
    current: Arc<RwLock<Arc<T>>>,
}

impl<T> Clone for PluginConfig<T> {
    fn clone(&self) -> Self {
        Self {
            default: self.default.clone(),
            current: self.current.clone(),
        }
    }
}

impl<T> PluginConfig<T> {
    /// 先持有插件默认值；有效 Hello 后、on_start 前装载磁盘配置。
    pub fn new(default: T) -> Self {
        let default = Arc::new(default);
        Self {
            current: Arc::new(RwLock::new(default.clone())),
            default,
        }
    }

    pub fn current(&self) -> Arc<T> {
        self.current
            .read()
            .expect("config snapshot lock poisoned")
            .clone()
    }

    fn publish(&self, new: Arc<T>) {
        let old = {
            let mut current = self.current.write().expect("config snapshot lock poisoned");
            std::mem::replace(&mut *current, new)
        };
        drop(old);
    }
}

impl Hooks {
    /// 注册配置及字段校验。未另设 on_reload 时，重载走宿主的正常停启流程。
    /// 校验错误只返回固定诊断，不向宿主转发插件自定义错误正文。
    pub fn with_config<T, V>(mut self, config: PluginConfig<T>, validate: V) -> Self
    where
        T: Serialize + DeserializeOwned + Send + Sync + 'static,
        V: Fn(&T) -> Result<()> + Send + Sync + 'static,
    {
        self.config = Some(register(config, Arc::new(validate), None, config_path));
        self
    }

    /// 注册原位重载。异步回调成功后才发布候选快照；回调不能阻塞执行器，
    /// 并负责取消安全及外部资源切换。不要同时配置独立的 on_reload。
    pub fn with_config_reload<T, V, F, Fut>(
        mut self,
        config: PluginConfig<T>,
        validate: V,
        reload: F,
    ) -> Self
    where
        T: Serialize + DeserializeOwned + Send + Sync + 'static,
        V: Fn(&T) -> Result<()> + Send + Sync + 'static,
        F: Fn(Arc<T>, Arc<T>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.config = Some(register(
            config,
            Arc::new(validate),
            Some(erase_callback(reload)),
            config_path,
        ));
        self
    }
}

fn register<T>(
    config: PluginConfig<T>,
    validate: Validator<T>,
    reload: Option<Callback<T>>,
    path: impl FnOnce() -> Result<PathBuf> + Send + 'static,
) -> ConfigSetup
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    Box::new(move |plain| Box::pin(setup(config, validate, reload, plain, path)))
}

fn erase_callback<T, F, Fut>(reload: F) -> Callback<T>
where
    F: Fn(Arc<T>, Arc<T>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    Arc::new(move |old, new| Box::pin(reload(old, new)))
}

#[cfg(test)]
pub(crate) fn fixture<T, V, F, Fut>(
    config: PluginConfig<T>,
    validate: V,
    path: PathBuf,
    reload: Option<F>,
) -> Hooks
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
    V: Fn(&T) -> Result<()> + Send + Sync + 'static,
    F: Fn(Arc<T>, Arc<T>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<()>> + Send + 'static,
{
    Hooks {
        config: Some(register(
            config,
            Arc::new(validate),
            reload.map(erase_callback),
            move || Ok(path),
        )),
        ..Hooks::default()
    }
}

fn config_path() -> Result<PathBuf> {
    let path = std::env::var_os(CONFIG_PATH_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("宿主未提供插件配置文件位置"))?;
    ensure!(
        path.is_absolute() && path.file_name().is_some(),
        "宿主未提供有效的绝对配置文件路径"
    );
    Ok(path)
}

async fn setup<T>(
    config: PluginConfig<T>,
    validate: Validator<T>,
    reload: Option<Callback<T>>,
    plain: Option<ReloadHook>,
    path: impl FnOnce() -> Result<PathBuf>,
) -> Result<Option<ReloadHook>>
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    ensure!(
        reload.is_none() || plain.is_none(),
        "不能同时注册两个插件重载钩子"
    );
    let loader = Arc::new(Loader {
        path: path()?,
        config,
        validate,
        read_slot: Arc::new(Semaphore::new(1)),
    });
    loader.config.publish(loader.load().await?);
    if reload.is_none() && plain.is_none() {
        return Ok(None);
    }
    let hook: ReloadHook = Arc::new(move || {
        let (loader, reload, plain) = (loader.clone(), reload.clone(), plain.clone());
        Box::pin(async move {
            let old = loader.config.current();
            let new = loader.load().await?;
            if let Some(reload) = reload {
                reload(old, new.clone())
                    .await
                    .map_err(|_| anyhow!("插件配置重载回调拒绝新配置"))?;
            } else if let Some(plain) = plain {
                let _ = plain().await?;
            }
            let publish: Publish = Box::new(move || loader.config.publish(new));
            Ok(Some(publish))
        })
    });
    Ok(Some(hook))
}

struct Loader<T> {
    path: PathBuf,
    config: PluginConfig<T>,
    validate: Validator<T>,
    read_slot: Arc<Semaphore>,
}

impl<T> Loader<T>
where
    T: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    async fn load(&self) -> Result<Arc<T>> {
        // 文件系统超时不可强制取消；读槽留在阻塞线程上，后续重载不会堆积磁盘作业。
        let permit = self
            .read_slot
            .clone()
            .try_acquire_owned()
            .map_err(|_| anyhow!("上一次插件配置读取仍在结束"))?;
        let (path, default, validate) = (
            self.path.clone(),
            self.config.default.clone(),
            self.validate.clone(),
        );
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            load_file(&path, &default, &validate)
        })
        .await
        .map_err(|_| anyhow!("插件配置读取或校验异常终止"))?
    }
}

fn load_file<T>(path: &Path, default: &Arc<T>, validate: &Validator<T>) -> Result<Arc<T>>
where
    T: Serialize + DeserializeOwned,
{
    let file = match open_config(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            checked(default.as_ref(), validate)?;
            create_default(path, default.as_ref())?;
            open_config(path).map_err(|error| file_error("打开", error))?
        }
        Err(error) => return Err(file_error("打开", error)),
    };
    let mut bytes = Vec::new();
    file.take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| file_error("读取", error))?;
    ensure!(bytes.len() <= MAX_CONFIG_BYTES, "插件配置超过 256 KiB");
    let text = std::str::from_utf8(&bytes).map_err(|_| anyhow!("插件配置不是有效的 UTF-8"))?;
    let value = serde_json::from_str(text).map_err(|error| {
        anyhow!(
            "插件配置 JSON 格式或字段类型无效（第 {} 行，第 {} 列）",
            error.line(),
            error.column()
        )
    })?;
    checked(&value, validate)?;
    Ok(Arc::new(value))
}

fn checked<T>(value: &T, validate: &Validator<T>) -> Result<()> {
    validate(value).map_err(|_| anyhow!("插件配置字段校验失败"))
}

fn open_config(path: &Path) -> io::Result<File> {
    let regular = |metadata: fs::Metadata| {
        if metadata.is_file() {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "配置必须是常规文件",
            ))
        }
    };
    regular(fs::metadata(path)?)?;
    let mut options = OpenOptions::new();
    options.read(true);
    // 排除检查与打开之间被替换成 FIFO 时的无限等待。
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let file = options.open(path)?;
    regular(file.metadata()?)?;
    Ok(file)
}

fn create_default(path: &Path, default: &impl Serialize) -> Result<()> {
    let parent = path.parent().context("配置文件缺少父目录")?;
    let bytes = serde_json::to_vec_pretty(default).map_err(|_| anyhow!("无法编码插件默认配置"))?;
    ensure!(bytes.len() <= MAX_CONFIG_BYTES, "插件默认配置超过 256 KiB");
    fs::create_dir_all(parent).map_err(|error| file_error("创建目录", error))?;
    let mut temporary =
        tempfile::NamedTempFile::new_in(parent).map_err(|error| file_error("暂存默认值", error))?;
    temporary
        .write_all(&bytes)
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|error| file_error("写入默认值", error))?;
    match temporary.persist_noclobber(path) {
        Ok(_) => Ok(()),
        // 同时启动的候选或管理员已占用路径；随后重新打开实际文件，不覆盖。
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(file_error("发布默认值", error.error)),
    }
}

fn file_error(step: &str, error: io::Error) -> anyhow::Error {
    anyhow!("插件配置{step}失败：{error}")
}
