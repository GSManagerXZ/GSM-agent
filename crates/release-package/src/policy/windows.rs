use super::*;
use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, LocalFree},
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SE_REGISTRY_KEY,
        },
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, SECURITY_ATTRIBUTES,
    },
    System::Registry::*,
};

pub use super::Target;

fn branch(target: Target, exception: bool) -> &'static str {
    match (target, exception) {
        (Target::Agent, false) => r"SOFTWARE\GSManager\Agent\PluginPolicy",
        (Target::Agent, true) => r"SOFTWARE\GSManager\Agent\PluginExceptions",
        (Target::Panel, _) => r"SOFTWARE\GSManager\Panel\PluginPolicy",
    }
}

fn standard_branch(target: Target) -> &'static str {
    match target {
        Target::Agent => r"SOFTWARE\GSManager\Agent\StandardDeployment",
        Target::Panel => r"SOFTWARE\GSManager\Panel\StandardDeployment",
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain([0]).collect()
}

pub fn directory_name(target: Target, path: &Path) -> Result<String> {
    let original = path.to_str().context("安装目录不是有效 Unicode")?;
    let path = original.strip_prefix(r"\\?\").unwrap_or(original);
    let bytes = path.as_bytes();
    let valid = |s: &str| {
        !s.is_empty()
            && !s.ends_with([' ', '.'])
            && !s.chars().any(|c| c.is_control() || "<>:\"/|?*".contains(c))
    };
    if bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && &bytes[1..3] == b":\\"
        && ((bytes.len() == 3 && matches!(target, Target::Agent))
            || path[3..].split('\\').all(valid))
    {
        return Ok(path.to_owned());
    }
    if matches!(target, Target::Agent) {
        let unc = original
            .strip_prefix(r"\\?\UNC\")
            .or_else(|| path.strip_prefix(r"\\"));
        if let Some(unc) = unc
            && unc.split('\\').count() >= 2
            && unc.split('\\').all(valid)
        {
            return Ok(format!(r"\\{unc}"));
        }
    }
    anyhow::bail!("无法以无歧义的 Windows 绝对安装目录登记签名策略")
}

struct Key(HKEY);
impl Drop for Key {
    fn drop(&mut self) {
        unsafe {
            RegCloseKey(self.0);
        }
    }
}
struct Local(*mut std::ffi::c_void);
impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

fn check(code: u32) -> Result<()> {
    if code == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code as i32)).context("访问受保护的签名策略注册表失败")
    }
}

fn protected(key: &Key) -> Result<()> {
    let flags = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION;
    let mut desc = Local(ptr::null_mut());
    check(unsafe {
        GetSecurityInfo(
            key.0.cast(),
            SE_REGISTRY_KEY,
            flags,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut desc.0,
        )
    })?;
    let mut sddl = ptr::null_mut();
    let mut len = 0u32;
    ensure!(
        unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                desc.0, 1, flags, &mut sddl, &mut len,
            )
        } != 0
            && len > 0
            && len <= 4096,
        "无法核对签名策略注册表权限"
    );
    let _free = Local(sddl.cast());
    let value = String::from_utf16(unsafe { std::slice::from_raw_parts(sddl, len as usize) })?;
    let value = value.trim_end_matches('\0');
    let dacl = value
        .strip_prefix("O:BAD:")
        .context("签名策略注册表不归系统管理员所有")?;
    let (control, aces) = dacl
        .split_once('(')
        .context("签名策略注册表没有明确的访问控制")?;
    let mut grants = aces.split('(').collect::<Vec<_>>();
    grants.sort_unstable();
    ensure!(
        control.starts_with('P') && grants == ["A;;KA;;;BA)", "A;;KA;;;SY)", "A;;KR;;;BU)"],
        "签名策略注册表未保持受保护的管理员／系统写权限"
    );
    Ok(())
}

fn open(branch: &str) -> Result<Option<Key>> {
    let subkey = wide(OsStr::new(branch));
    let mut handle = ptr::null_mut();
    let code = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            REG_OPTION_OPEN_LINK,
            KEY_READ | KEY_WOW64_64KEY,
            &mut handle,
        )
    };
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(code)?;
    let key = Key(handle);
    protected(&key)?;
    Ok(Some(key))
}

fn query(key: &Key, name: &[u16]) -> Result<Option<(u32, Vec<u8>)>> {
    let mut value = [0u8; 66];
    let mut size = value.len() as u32;
    let mut kind = 0;
    let code = unsafe {
        RegQueryValueExW(
            key.0,
            name.as_ptr(),
            ptr::null(),
            &mut kind,
            value.as_mut_ptr(),
            &mut size,
        )
    };
    if code == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    check(code)?;
    Ok(Some((kind, value[..size as usize].to_vec())))
}

fn lock_value(item: Option<(u32, Vec<u8>)>) -> Result<bool> {
    if let Some((kind, value)) = item {
        ensure!(
            kind == REG_DWORD && value == 1u32.to_le_bytes(),
            "部署锁注册表标记类型或内容损坏"
        );
        Ok(true)
    } else {
        Ok(false)
    }
}

fn exception_value(item: Option<(u32, Vec<u8>)>) -> Result<Option<String>> {
    item.map(|(kind, value)| {
        ensure!(
            kind == REG_SZ && value.len() == 66 && value[64..] == [0, 0],
            "本机未签名例外记录损坏"
        );
        let text: Vec<_> = value[..64]
            .chunks_exact(2)
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        parse_generation(&String::from_utf16(&text)?)
    })
    .transpose()
}

pub fn read_lock(target: Target, path: &Path) -> Result<bool> {
    read_flag(target, path, branch(target, false))
}

pub fn read_standard(target: Target, path: &Path) -> Result<bool> {
    read_flag(target, path, standard_branch(target))
}

fn read_flag(target: Target, path: &Path, branch: &str) -> Result<bool> {
    let name = wide(OsStr::new(&directory_name(target, path)?));
    let Some(key) = open(branch)? else {
        return Ok(false);
    };
    lock_value(query(&key, &name)?)
}

pub fn read_exception(path: &Path) -> Result<Option<String>> {
    let name = wide(OsStr::new(&directory_name(Target::Agent, path)?));
    let Some(key) = open(branch(Target::Agent, true))? else {
        return Ok(None);
    };
    exception_value(query(&key, &name)?)
}

// 仅写固定 HKLM 子键中的值，不读取或执行目标路径。调用者负责本机管理员授权和窗口确认。
pub fn write(target: Target, path: &Path, exception: Option<bool>) -> Result<()> {
    ensure!(
        !matches!(target, Target::Panel) || exception.is_none(),
        "面板无本机例外写入口"
    );
    if exception == Some(true) {
        ensure!(!read_lock(target, path)?, "此部署已禁用未签名插件安装");
    }
    write_value(target, path, branch(target, exception.is_some()), exception)
}

pub fn write_standard(target: Target, path: &Path) -> Result<()> {
    write_value(target, path, standard_branch(target), None)
}

fn write_value(target: Target, path: &Path, branch: &str, exception: Option<bool>) -> Result<()> {
    let name = wide(OsStr::new(&directory_name(target, path)?));
    let subkey = wide(OsStr::new(branch));
    // 不从既有第三方键继承写权限。已存在的键不得放宽或替换权限，只核对后使用。
    let sddl = wide(OsStr::new(
        "O:BAG:BAD:P(A;;KA;;;SY)(A;;KA;;;BA)(A;;KR;;;BU)",
    ));
    let mut descriptor = Local(ptr::null_mut());
    ensure!(
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                1,
                &mut descriptor.0,
                ptr::null_mut(),
            )
        } != 0,
        "无法建立签名策略注册表权限"
    );
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    let mut handle = ptr::null_mut();
    check(unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_READ | KEY_SET_VALUE | KEY_WOW64_64KEY,
            &attrs,
            &mut handle,
            ptr::null_mut(),
        )
    })?;
    let key = Key(handle);
    protected(&key)?;
    let current = query(&key, &name)?;
    match exception {
        None if !lock_value(current.clone())? => check(unsafe {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_DWORD,
                1u32.to_le_bytes().as_ptr(),
                4,
            )
        })?,
        Some(true) if exception_value(current.clone())?.is_none() => {
            let bytes: Vec<_> = wide(OsStr::new(&generation()?))
                .into_iter()
                .flat_map(u16::to_le_bytes)
                .collect();
            check(unsafe {
                RegSetValueExW(
                    key.0,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    bytes.as_ptr(),
                    bytes.len() as u32,
                )
            })?;
        }
        Some(false) if exception_value(current)?.is_some() => {
            check(unsafe { RegDeleteValueW(key.0, name.as_ptr()) })?
        }
        _ => (),
    }
    check(unsafe { RegFlushKey(key.0) })?;
    let verified = match exception {
        Some(value) => read_exception(path)?.is_some() == value,
        None => read_flag(target, path, branch)?,
    };
    ensure!(verified, "写入后无法核实签名策略");
    Ok(())
}
