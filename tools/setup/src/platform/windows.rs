use super::*;
use anyhow::bail;
#[path = "windows/boot.rs"]
pub(crate) mod boot;
pub(crate) use boot::autostart;
#[path = "windows/clients.rs"]
mod clients;
#[path = "windows/firewall.rs"]
pub(crate) mod firewall;
#[path = "windows/panel.rs"]
pub(crate) mod panel;
pub(super) use clients::stop_clients;
use std::os::windows::io::AsRawHandle;
use std::{
    ffi::{OsStr, OsString, c_void},
    fs::{File, OpenOptions},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    ptr::null_mut,
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, ERROR_SHARING_VIOLATION, FILETIME, HANDLE, LocalFree,
        WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        GetSecurityInfo, SE_FILE_OBJECT, SE_KERNEL_OBJECT,
    },
    Security::{
        DACL_SECURITY_INFORMATION, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        SECURITY_ATTRIBUTES, TOKEN_ELEVATION, TOKEN_QUERY, TOKEN_USER, TokenElevation, TokenUser,
    },
    Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT,
        GetFileInformationByHandle,
    },
    System::{
        Com::CoTaskMemFree,
        Threading::{
            CREATE_NO_WINDOW, CreateMutexW, GetCurrentProcess, GetProcessTimes, OpenProcess,
            OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
            ReleaseMutex, WaitForSingleObject,
        },
    },
    UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath},
};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(25);
const STOP_TIMEOUT: Duration = Duration::from_secs(35);
const SYNCHRONIZE: u32 = 0x0010_0000;

struct Handle(HANDLE);
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
struct Local(*mut c_void);
impl Drop for Local {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0);
        }
    }
}
fn wide(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}
unsafe fn from_wide_ptr(ptr: *const u16) -> OsString {
    let count = unsafe { (0..).find(|&i| *ptr.add(i) == 0).unwrap() };
    OsString::from_wide(unsafe { std::slice::from_raw_parts(ptr, count) })
}
fn token() -> Result<Handle> {
    let mut token = null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error()).context("无法读取当前用户令牌");
    }
    Ok(Handle(token))
}
fn current_sid() -> Result<String> {
    let token = token()?;
    let mut size = 0;
    unsafe {
        GetTokenInformation(token.0, TokenUser, null_mut(), 0, &mut size);
    }
    ensure!(
        size as usize >= std::mem::size_of::<TOKEN_USER>(),
        "当前用户令牌损坏"
    );
    let mut buffer = vec![0usize; (size as usize).div_ceil(std::mem::size_of::<usize>())];
    let mut sid = null_mut();
    unsafe {
        if GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        ) == 0
            || ConvertSidToStringSidW((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid)
                == 0
        {
            return Err(io::Error::last_os_error()).context("无法读取当前用户 SID");
        }
        let _sid = Local(sid.cast());
        from_wide_ptr(sid)
            .into_string()
            .map_err(|_| anyhow::anyhow!("当前用户 SID 无法识别"))
    }
}
pub(super) fn is_admin() -> Result<bool> {
    let token = token()?;
    let mut elevation = TOKEN_ELEVATION::default();
    let mut size = 0;
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            (&mut elevation as *mut TOKEN_ELEVATION).cast(),
            std::mem::size_of_val(&elevation) as u32,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("无法判断当前令牌是否已提升");
    }
    Ok(elevation.TokenIsElevated != 0)
}

pub(crate) fn write_policy_lock(
    target: crate::plugin_policy::Target,
    root: &Path,
    standard: bool,
) -> Result<()> {
    use crate::plugin_policy::{LOCK_HELPER, Target};
    use gsm_release_package::policy::windows as policy;
    let (name, registered) = match target {
        Target::Agent => ("agent", policy::Target::Agent),
        Target::Panel => ("panel", policy::Target::Panel),
    };
    let normalized = policy::directory_name(registered, root)?;
    if is_admin()? {
        return if standard {
            policy::write_standard(registered, root)
        } else {
            policy::write(registered, root, None)
        };
    }
    // 路径经过严格规范核对（无引号及尾反斜杠）。提升后的模式仅写选中组件的固定注册表键，绝不访问此路径。
    let mode = if standard { " standard" } else { "" };
    let args = format!("{LOCK_HELPER} {name} \"{normalized}\"{mode}");
    ensure!(
        elevated_setup("部署锁", &args)? == 0,
        "部署锁帮助程序未确认成功；请检查现有标记与权限"
    );
    Ok(())
}

fn elevated_setup(operation: &str, parameters: &str) -> Result<u32> {
    use windows_sys::Win32::{
        System::Threading::GetExitCodeProcess,
        UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW},
    };
    let exe = wide(std::env::current_exe()?.as_os_str());
    let verb = wide(OsStr::new("runas"));
    let args = wide(OsStr::new(parameters));
    let mut request = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: verb.as_ptr(),
        lpFile: exe.as_ptr(),
        lpParameters: args.as_ptr(),
        ..Default::default()
    };
    ensure!(
        unsafe { ShellExecuteExW(&mut request) } != 0 && !request.hProcess.is_null(),
        "未获系统管理员确认或无法启动{operation}帮助程序：{}",
        io::Error::last_os_error()
    );
    let process = Handle(request.hProcess);
    ensure!(
        wait(process.0, Duration::from_secs(120))?,
        "等待{operation}回执超时；请先读取实际状态，不要盲目重试"
    );
    let mut code = 0;
    ensure!(
        unsafe { GetExitCodeProcess(process.0, &mut code) } != 0,
        "无法读取{operation}回执：{}",
        io::Error::last_os_error()
    );
    Ok(code)
}

fn local_app_data() -> Result<PathBuf> {
    let mut path = null_mut();
    let result = unsafe { SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, null_mut(), &mut path) };
    ensure!(
        result >= 0 && !path.is_null(),
        "无法定位当前用户 LocalAppData，HRESULT=0x{:08x}",
        result as u32
    );
    let value = unsafe { from_wide_ptr(path) };
    unsafe {
        CoTaskMemFree(path.cast());
    }
    Ok(value.into())
}
pub(super) fn default_root() -> Result<PathBuf> {
    Ok(local_app_data()?.join("GSManager"))
}
fn registry() -> Result<PathBuf> {
    Ok(local_app_data()?.join("GSManager Setup Registration"))
}
fn anchor_path() -> Result<PathBuf> {
    Ok(registry()?.join("registration.json"))
}

fn dos_root(path: &Path) -> Result<()> {
    use std::path::Prefix;
    ensure!(
        matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))),
        "安装位置须为可核对 ACL 的绝对目录，不能使用设备命名空间"
    );
    for part in path.components() {
        if let Component::Normal(value) = part {
            let value = value.to_str().context("无法编码 Windows 路径")?;
            ensure!(
                !value.ends_with([' ', '.'])
                    && !value.contains([':', '"', '|', '*', '?', '<', '>']),
                "安装位置含 Windows 无法区分的路径组件：{value}"
            );
        }
    }
    Ok(())
}
fn winpath(path: &Path) -> Result<Vec<u16>> {
    dos_root(path)?;
    let path = path.to_str().context("无法编码 Windows 路径")?;
    let normalized = path.replace('/', "\\");
    let extended = if normalized.starts_with(r"\\?\") {
        normalized
    } else if let Some(unc) = normalized.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{normalized}")
    };
    Ok(wide(OsStr::new(&extended)))
}

fn trusted_sid(sid: &str, current: &str) -> bool {
    matches!(
        sid,
        "SY" | "BA"
            | "TI"
            | "S-1-5-18"
            | "S-1-5-32-544"
            | "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"
    ) || sid == current
}
fn verify_acl(path: &Path, ancestor: bool) -> Result<()> {
    let current = sddl_account(&current_sid()?)?;
    let path_w = winpath(path)?;
    let mut sd = null_mut();
    let flags = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let result = unsafe {
        GetNamedSecurityInfoW(
            path_w.as_ptr(),
            SE_FILE_OBJECT,
            flags,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        )
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32))
            .with_context(|| format!("无法核对路径 ACL：{}", path.display()));
    }
    let _sd = Local(sd);
    let text = acl_text(sd)?;
    ensure!(
        safe_sddl(&text, &current, ancestor),
        "{} 有其他普通用户可改写、替换或接管的权限，拒绝使用该安装路径",
        path.display()
    );
    Ok(())
}
fn acl_text(sd: *mut c_void) -> Result<String> {
    let mut text = null_mut();
    let flags = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    if unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(sd, 1, flags, &mut text, null_mut())
    } == 0
    {
        return Err(io::Error::last_os_error()).context("无法解析安全描述符");
    }
    let _text = Local(text.cast());
    unsafe { from_wide_ptr(text) }
        .into_string()
        .map_err(|_| anyhow::anyhow!("无效 ACL 文本"))
}
fn security_descriptor(sddl: &str) -> Result<Local> {
    let sddl = wide(OsStr::new(sddl));
    let mut descriptor = null_mut();
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error()).context("无法生成私有安全描述符");
    }
    Ok(Local(descriptor))
}
fn attrs(descriptor: &Local) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    }
}

fn sddl_parts(text: &str) -> Option<(&str, &str)> {
    text.strip_prefix("O:")?.split_once("D:")
}
fn sddl_account(sid: &str) -> Result<String> {
    // Windows 可能把内置 Administrator 的数字 SID 转为 LA。用系统的同一转换取出该账户的表示，不把 LA 加入信任名单。
    let descriptor = security_descriptor(&format!("O:{sid}D:(A;;GA;;;{sid})"))?;
    let text = acl_text(descriptor.0)?;
    let (owner, _) = sddl_parts(&text).context("无法识别 Windows 账户的 SDDL 标识")?;
    Ok(owner.to_owned())
}
fn safe_sddl(text: &str, user: &str, ancestor: bool) -> bool {
    let Some((owner, acl)) = sddl_parts(text) else {
        return false;
    };
    if !trusted_sid(owner, user) || acl.contains("NO_ACCESS_CONTROL") || !acl.contains('(') {
        return false;
    }
    for ace in acl.split('(').skip(1) {
        let Some((ace, rest)) = ace.split_once(')') else {
            return false;
        };
        if !rest.is_empty() {
            return false;
        }
        let fields: Vec<_> = ace.split(';').collect();
        if fields.len() != 6 {
            return false;
        }
        if fields[0] == "D" || fields[1].contains("IO") || trusted_sid(fields[5], user) {
            continue;
        }
        if fields[0] != "A" {
            return false;
        }
        let rights = fields[2];
        let dangerous = if let Some(mask) = rights.strip_prefix("0x") {
            let Ok(mask) = u32::from_str_radix(mask, 16) else {
                return false;
            };
            let mutation = 0x500d_0150 | if ancestor { 0 } else { 0x6 };
            mask & mutation != 0
        } else {
            rights.as_bytes().chunks(2).any(|code| match code {
                b"RC" | b"GR" | b"GX" | b"FR" | b"FX" | b"LC" | b"LO" | b"RP" => false,
                b"CC" | b"DC" => !ancestor, // FILE_ADD_FILE / FILE_ADD_SUBDIRECTORY 不可替换固定子项。
                _ => true,
            })
        };
        if dangerous {
            return false;
        }
    }
    true
}

fn exists(path: &Path, directory: bool) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
                    && if directory {
                        meta.is_dir()
                    } else {
                        meta.is_file()
                    },
                "{} 必须是常规{}、不能是链接或重解析点",
                path.display(),
                if directory { "目录" } else { "文件" }
            );
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("无法访问 {}", path.display())),
    }
}
fn verify_dir(path: &Path) -> Result<()> {
    dos_root(path)?;
    let parents: Vec<_> = path.ancestors().collect();
    for item in parents.into_iter().rev() {
        ensure!(exists(item, true)?, "安装目录不存在：{}", item.display());
        verify_acl(item, item != path)?;
    }
    Ok(())
}
fn create_dir(path: &Path) -> Result<()> {
    let parent = path.parent().context("安装目录没有父级")?;
    // 祖先允许用户新建子项，但目标通过原子创建的显式 DACL 保护，绝不替换现有目录。
    for item in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
        ensure!(
            exists(item, true)?,
            "安装目录父级不存在：{}",
            item.display()
        );
        verify_acl(item, true)?;
    }
    let sid = current_sid()?;
    let descriptor =
        security_descriptor(&format!("O:{sid}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;{sid})"))?;
    let attrs = attrs(&descriptor);
    if unsafe { CreateDirectoryW(winpath(path)?.as_ptr(), &attrs) } == 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(error).with_context(|| format!("无法创建目录 {}", path.display()));
        }
    }
    verify_dir(path)
}
pub(super) fn updater_directory(path: &Path, create: bool) -> Result<bool> {
    if create {
        create_dir(path)?;
    } else if !exists(path, true)? {
        return Ok(false);
    }
    verify_dir(path)?;
    Ok(true)
}

pub(super) fn updater_file(path: &Path) -> Result<bool> {
    controlled_file(path)
}

fn controlled_file(path: &Path) -> Result<bool> {
    verify_dir(path.parent().context("文件没有父级")?)?;
    if !exists(path, false)? {
        return Ok(false);
    }
    verify_acl(path, false)?;
    check_link_count(&File::open(path)?, path)?;
    Ok(true)
}
fn check_link_count(file: &File, path: &Path) -> Result<()> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error()).context("无法核对文件链接数");
    }
    ensure!(
        info.nNumberOfLinks == 1,
        "后台管理文件不能是硬链接：{}",
        path.display()
    );
    Ok(())
}
fn anchor() -> Result<Option<Service>> {
    let directory = registry()?;
    if !exists(&directory, true)? {
        return Ok(None);
    }
    let path = anchor_path()?;
    if !controlled_file(&path)? {
        return Ok(None);
    }
    read_anchor(&path)
}
pub(super) fn discover() -> Result<Option<Service>> {
    let Some(service) = anchor()? else {
        return Ok(None);
    };
    for directory in [
        service.root().to_path_buf(),
        service.root().join("bin"),
        service.management(),
        service.state(),
    ] {
        if exists(&directory, true)? {
            verify_dir(&directory)?;
        }
    }
    Ok(Some(service))
}
pub(super) fn prepare_root(service: &Service) -> Result<()> {
    dos_root(service.root())?;
    ensure!(
        anchor()?.is_none_or(|old| old.root() == service.root()),
        "另一个目录已有当前用户安装登记"
    );
    create_dir(service.root())?;
    create_dir(&service.root().join("bin"))?;
    create_dir(&service.management())?;
    if exists(&service.state(), true)? {
        verify_dir(&service.state())?;
    }
    // 首启状态由 Agent 创建并核对当前用户的精确 ACL。
    Ok(())
}
pub(super) fn prepare_staging(service: &Service, path: &Path) -> Result<()> {
    verify_dir(&service.management())?;
    verify_dir(path)
}
pub(super) fn remember(service: &Service) -> Result<()> {
    create_dir(&registry()?)?;
    if let Some(old) = anchor()? {
        ensure!(
            old.root() == service.root(),
            "另一个目录已有当前用户安装登记"
        );
        return Ok(());
    }
    write_anchor(&anchor_path()?, service)
}
pub(super) fn forget(service: &Service) -> Result<()> {
    let _lock = lock()?;
    if let Some(old) = anchor()? {
        ensure!(
            old == *service && !managed(&old)?,
            "拒绝移除用于其他安装或未注销的登记"
        );
        fs::remove_file(anchor_path()?)?;
        match fs::remove_dir(registry()?) {
            // 若有外来文件，不清理它们；空目录才会被移除。
            Ok(()) => (),
            Err(error) if error.kind() == io::ErrorKind::DirectoryNotEmpty => (),
            Err(error) => return Err(error).context("清理当前用户安装锚点目录失败"),
        }
    }
    Ok(())
}

pub struct InstallationLock(Handle);
impl Drop for InstallationLock {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0.0);
        }
    }
}
pub(super) fn installation_lock() -> Result<InstallationLock> {
    named_lock("installation")
}
fn lock() -> Result<InstallationLock> {
    named_lock("background")
}
fn named_lock(kind: &str) -> Result<InstallationLock> {
    let sid = current_sid()?;
    // 同一用户的不同登录会话共享一把锁；命名对象在最后持有者退出后自动清除。
    let name = wide(OsStr::new(&format!("Global\\GSManagerSetup-{sid}-{kind}")));
    let sd = security_descriptor(&format!("O:{sid}D:P(A;;GA;;;SY)(A;;GA;;;{sid})"))?;
    let raw = unsafe { CreateMutexW(&attrs(&sd), 0, name.as_ptr()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error()).context("无法建立当前用户安装事务锁");
    }
    let handle = Handle(raw);
    let mut actual = Local(null_mut());
    let result = unsafe {
        GetSecurityInfo(
            raw,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut actual.0,
        )
    };
    if result != 0 {
        return Err(io::Error::from_raw_os_error(result as i32))
            .context("无法核对安装事务锁的权限");
    }
    let text = acl_text(actual.0)?;
    let expected = acl_text(sd.0)?;
    let (owner, _) = sddl_parts(&expected).context("无法识别安装事务锁的预期所有者")?;
    ensure!(
        sddl_parts(&text).is_some_and(|(actual_owner, _)| actual_owner == owner)
            && safe_sddl(&text, owner, false),
        "安装事务锁归属或权限不匹配"
    );
    match unsafe { WaitForSingleObject(raw, 120_000) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(InstallationLock(handle)),
        WAIT_TIMEOUT => bail!("另一个安装器正在执行操作，请稍后重试"),
        _ => Err(io::Error::last_os_error()).context("无法锁定当前用户安装事务"),
    }
}
fn verify_registration(service: &Service) -> Result<bool> {
    if let Some(old) = anchor()? {
        ensure!(
            old == *service,
            "后台登记不再匹配安装目录或节点地址，请重新打开安装器"
        );
        Ok(managed(service)?)
    } else {
        Ok(false)
    }
}
fn managed(_service: &Service) -> Result<bool> {
    controlled_file(&registry()?.join("enabled"))
}
fn metadata_path() -> Result<PathBuf> {
    Ok(registry()?.join("process.json"))
}

fn read_record<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    if !controlled_file(path)? {
        return Ok(None);
    }
    Ok(Some(
        serde_json::from_reader(File::open(path)?).context("后台登记记录损坏")?,
    ))
}
fn write_record(path: &Path, record: &impl Serialize) -> Result<()> {
    let mut f = tempfile::NamedTempFile::new_in(path.parent().context("后台记录缺少父目录")?)?;
    serde_json::to_writer(&mut f, record)?;
    f.as_file().sync_all()?;
    f.persist(path).context("无法保存后台登记")?;
    Ok(())
}
#[derive(Debug, Deserialize, Serialize)]
enum Run {
    Pending {
        #[serde(default)]
        guarded: bool,
    },
    Process {
        pid: u32,
        creation: u64,
    },
    Failed(String),
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Health {
    pid: u32,
    boot_id: String,
}

fn process(pid: u32) -> Result<Option<Handle>> {
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | SYNCHRONIZE, 0, pid) };
    if h.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            return Ok(None);
        }
        return Err(error).context("无法核对后台进程句柄");
    }
    Ok(Some(Handle(h)))
}
fn wait(handle: HANDLE, timeout: Duration) -> Result<bool> {
    match unsafe { WaitForSingleObject(handle, timeout.as_millis() as u32) } {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        _ => Err(io::Error::last_os_error()).context("无法等待后台进程"),
    }
}
fn creation(handle: HANDLE) -> Result<u64> {
    let mut at = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetProcessTimes(handle, &mut at, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error()).context("无法核对后台进程创建时间");
    }
    Ok((u64::from(at.dwHighDateTime) << 32) | u64::from(at.dwLowDateTime))
}
fn matches_binary(handle: HANDLE, executable: &Path) -> Result<bool> {
    if wait(handle, Duration::ZERO)? {
        return Ok(false);
    }
    let mut path = vec![0; 32768];
    let mut size = path.len() as u32;
    if unsafe { QueryFullProcessImageNameW(handle, 0, path.as_mut_ptr(), &mut size) } == 0 {
        if wait(handle, Duration::ZERO)? {
            return Ok(false);
        }
        return Err(io::Error::last_os_error()).context("无法核对后台进程程序路径");
    }
    let path = PathBuf::from(OsString::from_wide(&path[..size as usize]));
    Ok(path.canonicalize()? == executable.canonicalize()?)
}
fn known_process(service: &Service, pid: u32, when: u64) -> Result<Option<Handle>> {
    if let Some(handle) = process(pid)?
        && creation(handle.0)? == when
        && matches_binary(handle.0, &service.agent())?
    {
        return Ok(Some(handle));
    }
    Ok(None)
}
fn health(service: &Service) -> Result<Health> {
    let output = service
        .agent_command()?
        .arg("health")
        .output()
        .context("无法检查后台节点的真实 gRPC 就绪状态")?;
    ensure!(
        output.status.success(),
        "节点尚未就绪：{}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}
fn active_boot(service: &Service) -> Result<Health> {
    // R1 的私有控制记录用于停止。端口或 TLS 健康检查失败不等于本机停止控制不可用。
    let path = service.state().join("active-node.json");
    read_record(&path)?.context("Agent 未发布本机启动代次")
}
fn log_index() -> Result<PathBuf> {
    Ok(registry()?.join("background-log.json"))
}
fn log_directory(service: &Service) -> PathBuf {
    service.state().join("logs")
}
fn backend_log(service: &Service) -> Result<Option<PathBuf>> {
    let index = log_index()?;
    if !exists(index.parent().unwrap(), true)? {
        return Ok(None);
    }
    let Some(name): Option<String> = read_record(&index)? else {
        return Ok(None);
    };
    ensure!(
        name.strip_prefix("setup-background-")
            .and_then(|v| v.strip_suffix(".log"))
            .is_some_and(|suffix| !suffix.is_empty()
                && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())),
        "后台日志登记损坏"
    );
    Ok(Some(log_directory(service).join(name)))
}
fn last_log(service: &Service) -> Result<String> {
    let Some(path) = backend_log(service)? else {
        return Ok(String::new());
    };
    if !exists(path.parent().unwrap(), true)? || !controlled_file(&path)? {
        return Ok(String::new());
    }
    use std::io::{Read, Seek, SeekFrom};
    let mut f = File::open(path)?;
    let size = f.metadata()?.len();
    f.seek(SeekFrom::Start(size.saturating_sub(16 * 1024)))?;
    let mut contents = Vec::new();
    f.take(16 * 1024).read_to_end(&mut contents)?;
    Ok(String::from_utf8_lossy(&contents).trim().to_owned())
}

fn launch_guard_path() -> Result<PathBuf> {
    Ok(registry()?.join("launch.guard"))
}

fn guard_open(path: &Path, create: bool) -> Result<Option<File>> {
    verify_dir(path.parent().context("启动保护句柄没有父目录")?)?;
    if exists(path, false)? {
        verify_acl(path, false)?;
    } else {
        ensure!(create, "异常中断后启动保护文件缺失，不能证明旧进程已退出");
    }
    // 不共享读、写或删除。CreateProcess 复制 stdin HANDLE，不重新打开文件，
    // 因此即使父进程崩溃，尚未拿到 Agent 租约的子进程仍保持此保护。
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(create)
        .truncate(false)
        .share_mode(0)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {
            return Ok(None);
        }
        Err(error) => return Err(error).context("无法打开后台启动保护文件"),
    };
    check_link_count(&file, path)?;
    Ok(Some(file))
}

fn agent_lease_idle(path: &Path) -> Result<Option<Option<File>>> {
    if !controlled_file(path)? {
        return Ok(Some(None));
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(Some(file))),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Ok(None)
        }
        Err(error) => Err(error).context("无法核对 Agent 状态租约"),
    }
}

// 同时持有两个证明直到移除 Pending。调用者写入前还必须持有安装器后台互斥量。
fn pending_clearance(guard: &Path, lease: &Path) -> Result<Option<(File, Option<File>)>> {
    let Some(guard) = guard_open(guard, false)? else {
        return Ok(None);
    };
    Ok(agent_lease_idle(lease)?.map(|lease| (guard, lease)))
}
fn service_clearance(service: &Service) -> Result<Option<(File, Option<File>)>> {
    pending_clearance(&launch_guard_path()?, &service.state().join("agent.lock"))
}
fn recover_pending(service: &Service) -> Result<()> {
    let path = metadata_path()?;
    if let Some(Run::Pending { guarded }) = read_record(&path)? {
        ensure!(
            guarded,
            "旧后台启动无保护句柄，不能证明其进程已退出；不会接管其他进程"
        );
        let _proof = service_clearance(service)?.context(
            "上次启动的保护句柄或 Agent 状态租约仍被占用；无法核对归属，不会启动或停止其他进程",
        )?;
        fs::remove_file(path).context("无法清除已失效的后台启动记录")?;
    }
    Ok(())
}

pub(super) fn status(service: &Service) -> Result<Status> {
    if !verify_registration(service)? {
        return Ok(Status::Missing);
    }
    Ok(match read_record(&metadata_path()?)? {
        None => Status::Stopped,
        Some(Run::Failed(reason)) => Status::Failed(reason),
        Some(Run::Process { pid, creation }) => match known_process(service, pid, creation)? {
            Some(_) => Status::Running { pid },
            None => Status::Failed(format!("后台 Agent 已退出；{}", last_log(service)?)),
        },
        Some(Run::Pending { guarded: true }) => match service_clearance(service) {
            Ok(Some(_)) => Status::Failed(
                "上次启动中断，已确认保护句柄和状态租约均空闲；从菜单停止或启动即可恢复".into(),
            ),
            _ => Status::Starting,
        },
        Some(Run::Pending { guarded: false }) => Status::Starting,
    })
}

pub(super) fn register(service: &Service) -> Result<()> {
    let _lock = lock()?;
    ensure!(controlled_file(&service.agent())?, "未安装 Agent 程序");
    ensure!(
        anchor()?.as_ref() == Some(service),
        "不存在匹配的当前用户安装锚点"
    );
    let path = registry()?.join("enabled");
    if !controlled_file(&path)? {
        File::create_new(path)?.sync_all()?;
    }
    Ok(())
}
pub(super) fn start(service: &Service) -> Result<()> {
    let _lock = lock()?;
    ensure!(verify_registration(service)?, "尚未登记后台节点");
    recover_pending(service)?;
    match status(service)? {
        Status::Running { .. } => return Ok(()),
        Status::Stopped | Status::Failed(_) => (),
        state => bail!("不能从当前后台状态启动：{state:?}"),
    }
    if let Ok(health) = health(service) {
        bail!("状态目录已由其他节点使用（PID={}）；不会接管", health.pid);
    }
    let mut command = agent_command(service)?;
    // 上面的 R1 health 调用即使尚未就绪，也会先创建并核对私有 state。
    // 原子创建本次独有的日志，避免截断其他日志或用户事先放置的同名文件。
    let directory = log_directory(service);
    create_dir(&directory)?;
    let log = tempfile::Builder::new()
        .prefix("setup-background-")
        .suffix(".log")
        .tempfile_in(directory)?;
    let name = log
        .path()
        .file_name()
        .and_then(OsStr::to_str)
        .context("无法编码后台日志文件名")?;
    write_record(&log_index()?, &name)?;
    let (file, _) = log.keep()?;
    let guard =
        guard_open(&launch_guard_path()?, true)?.context("另一个后台进程仍持有启动保护句柄")?;
    command
        .args(service.serve_arguments())
        .stdin(guard)
        .stdout(file.try_clone()?)
        .stderr(file);
    let path = metadata_path()?;
    write_record(&path, &Run::Pending { guarded: true })?;
    let spawned = command.spawn();
    drop(command);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => {
            write_record(&path, &Run::Failed(error.to_string()))?;
            return Err(error).context("无法启动 Agent 后台进程");
        }
    };
    let pid = child.id();
    write_record(
        &path,
        &Run::Process {
            pid,
            creation: creation(child.as_raw_handle())?,
        },
    )?;
    let deadline = Instant::now() + LAUNCH_TIMEOUT;
    loop {
        if let Some(code) = child.try_wait()? {
            let reason = format!("Agent 就绪前退出（{code}）：{}", last_log(service)?);
            write_record(&path, &Run::Failed(reason.clone()))?;
            bail!("{reason}");
        }
        if health(service).is_ok_and(|reply| reply.pid == pid) {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "后台进程已启动但 gRPC 未验证就绪；不会未经核对强杀，查看日志后可重试停止"
        );
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn stop_locked(service: &Service) -> Result<()> {
    if !verify_registration(service)? {
        return Ok(());
    }
    recover_pending(service)?;
    let path = metadata_path()?;
    let owned = match read_record(&path)? {
        None | Some(Run::Failed(_)) => None,
        Some(Run::Process { pid, creation }) => {
            known_process(service, pid, creation)?.map(|handle| (pid, handle))
        }
        Some(Run::Pending { .. }) => bail!("上次后台启动未保存进程归属，不能停止其他进程"),
    };
    if let Some((pid, handle)) = owned {
        let reply =
            active_boot(service).context("后台进程存在，但无法取得可核对的启动代次；不强制终止")?;
        ensure!(
            reply.pid == pid && !wait(handle.0, Duration::ZERO)?,
            "节点归属已变化；不停止其他进程"
        );
        let result = service
            .agent_command()?
            .args(["stop", "--boot-id", &reply.boot_id])
            .output();
        if !wait(handle.0, STOP_TIMEOUT)? {
            match result {
                Ok(output) if !output.status.success() => bail!(
                    "Agent 未退出：{}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ),
                Err(error) => return Err(error).context("停止请求失败且未确认后台退出"),
                Ok(_) => bail!("等待原后台进程退出超时；未强制停止"),
            }
        }
    }
    if controlled_file(&path)? {
        fs::remove_file(path)?;
    }
    Ok(())
}
pub(super) fn stop(service: &Service) -> Result<()> {
    let _lock = lock()?;
    stop_locked(service)
}
pub(super) fn unregister(service: &Service) -> Result<()> {
    let _lock = lock()?;
    if verify_registration(service)? {
        stop_locked(service)?;
        let index = log_index()?;
        if controlled_file(&index)? {
            fs::remove_file(index)?;
        }
        let guard = launch_guard_path()?;
        if controlled_file(&guard)? {
            fs::remove_file(guard)?;
        }
        fs::remove_file(registry()?.join("enabled"))?;
    }
    Ok(())
}
pub(super) fn reconfigure(old: &Service, next: &Service) -> Result<()> {
    let _lock = lock()?;
    ensure!(
        matches!(status(old)?, Status::Stopped | Status::Failed(_)),
        "仅能修改已登记且停止的后台节点配置"
    );
    write_record(&anchor_path()?, next)
}
pub(super) fn logs(service: &Service) -> Result<String> {
    if let Some(path) = backend_log(service)? {
        return Ok(format!(
            "当前用户后台启动日志：{}\n{}",
            path.display(),
            last_log(service)?
        ));
    }
    Ok("当前用户后台尚无启动日志".into())
}
pub(super) fn agent_command(service: &Service) -> Result<Command> {
    installed_command(service, &service.agent())
}
pub(super) fn client_command(service: &Service) -> Result<Command> {
    installed_command(service, &service.root().join("bin/gsm-dev-client.exe"))
}
pub(super) fn installed_command(service: &Service, executable: &Path) -> Result<Command> {
    ensure!(
        controlled_file(executable)?,
        "未安装可核对的程序 {}",
        executable.display()
    );
    if exists(&service.state(), true)? {
        verify_dir(&service.state())?;
    }
    let mut command = Command::new(executable);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .current_dir(service.root());
    Ok(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_user_directory_and_process_handle_without_registration() -> Result<()> {
        let base = local_app_data()?;
        let temp = tempfile::tempdir_in(&base)?;
        let directory = temp.path().join("GSM Unicode 中文 and spaces");
        create_dir(&directory)?;
        let file = directory.join("owned.exe");
        fs::write(&file, b"fixture")?;
        assert!(controlled_file(&file)?);
        let alias = directory.join("alias.exe");
        fs::hard_link(&file, &alias)?;
        assert!(controlled_file(&file).is_err());
        let handle = process(std::process::id())?.unwrap();
        assert!(!wait(handle.0, Duration::ZERO)?);
        assert_ne!(creation(handle.0)?, 0);
        let fixture = format!("test-{}", std::process::id());
        let lock = named_lock(&fixture)?;
        let reentrant = named_lock(&fixture)?;
        drop(reentrant);
        drop(lock);
        Ok(())
    }
    #[test]
    #[ignore = "仅由后台启动保护测试作为子进程调用"]
    fn launch_guard_child_fixture() {
        std::thread::sleep(Duration::from_secs(15));
    }

    #[test]
    fn pending_recovery_requires_child_handle_and_agent_lease_to_be_idle() -> Result<()> {
        let temp = tempfile::tempdir_in(local_app_data()?)?;
        let guard = temp.path().join("launch.guard");
        let lease = temp.path().join("agent.lock");
        let mut command = Command::new(std::env::current_exe()?);
        command
            .args(["--ignored", "launch_guard_child_fixture"])
            .stdin(guard_open(&guard, true)?.context("无法建立测试保护句柄")?)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW);
        let mut child = command.spawn()?;
        drop(command);
        let observed = pending_clearance(&guard, &lease);
        child.kill()?;
        child.wait()?;
        assert!(observed?.is_none(), "父进程关闭句柄后仍须由子进程保持保护");
        assert!(
            pending_clearance(&guard, &lease)?.is_some(),
            "没有活动子进程或租约时必须可恢复"
        );
        let held = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&lease)?;
        fs2::FileExt::try_lock_exclusive(&held)?;
        assert!(
            pending_clearance(&guard, &lease)?.is_none(),
            "状态租约忙时不得清除启动记录"
        );
        drop(held);
        assert!(pending_clearance(&guard, &lease)?.is_some());
        Ok(())
    }

    #[test]
    fn built_in_administrator_sddl_alias_matches_only_its_account() -> Result<()> {
        use windows_sys::Win32::Security::GetSecurityDescriptorOwner;

        let descriptor = security_descriptor("O:LAD:P(A;;GA;;;SY)(A;;GA;;;LA)")?;
        let mut owner = null_mut();
        let mut defaulted = 0;
        ensure!(
            unsafe { GetSecurityDescriptorOwner(descriptor.0, &mut owner, &mut defaulted) } != 0,
            "无法读取内置管理员测试 SID"
        );
        let mut sid = null_mut();
        ensure!(
            unsafe { ConvertSidToStringSidW(owner, &mut sid) } != 0,
            "无法转换内置管理员测试 SID"
        );
        let _sid = Local(sid.cast());
        let sid = unsafe { from_wide_ptr(sid) };
        let account = sddl_account(sid.to_str().context("测试 SID 无法识别")?)?;
        let text = acl_text(descriptor.0)?;
        assert!(safe_sddl(&text, &account, false));
        let foreign = "S-1-5-21-1-2-3-1000";
        assert!(!safe_sddl(&text, foreign, false));
        let (_, acl) = sddl_parts(&text).unwrap();
        assert!(!safe_sddl(&format!("O:SYD:{acl}"), foreign, false));
        Ok(())
    }

    #[test]
    fn rejects_foreign_mutation_and_unsafe_owner() {
        let user = "S-1-5-21-1-2-3-1000";
        assert!(safe_sddl(
            "O:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FR;;;BU)",
            user,
            false
        ));
        assert!(safe_sddl(
            "O:BAD:AI(A;;0x4;;;AU)(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)",
            user,
            true
        ));
        assert!(!safe_sddl("O:BAD:AI(A;;0x4;;;AU)", user, false));
        assert!(!safe_sddl("O:BAD:(A;;0x40;;;BU)", user, true));
        assert!(!safe_sddl("O:BUD:(A;;FR;;;BU)", user, false));
    }
}
