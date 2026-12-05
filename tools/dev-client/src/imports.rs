use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use gsm_node_api::AccessInfo;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use uuid::Uuid;
use zeroize::Zeroizing;

pub const DEFAULT_DIR: &str = "dev-client-imports";
const REGISTRY_DIR: &str = ".gsm-nodes";
const MANUAL_DIR: &str = "manual";
const MAX_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub struct Imports(PathBuf);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedNode {
    pub name: String,
    pub file: String,
    pub expected_node: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManualNode {
    pub name: String,
    pub expected_node: String,
    pub access: AccessInfo,
}

impl Imports {
    pub fn new(path: PathBuf) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        #[cfg(windows)]
        if !matches!(
            path.components().next(),
            Some(std::path::Component::Prefix(prefix))
                if matches!(prefix.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_) | std::path::Prefix::UNC(_, _) | std::path::Prefix::VerbatimUNC(_, _))
        ) {
            return Err(invalid());
        }
        Ok(Self(path))
    }

    pub fn initialize(&self) -> io::Result<()> {
        match check_path(&self.0, true) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                directory_builder().recursive(true).create(&self.0)?;
                check_path(&self.0, true)
            }
            result => result,
        }
    }

    pub fn directory(&self) -> &Path {
        &self.0
    }

    pub fn access(&self, file: &str) -> io::Result<AccessInfo> {
        if !valid_filename(file) {
            return Err(invalid());
        }
        check_path(&self.0, true)?;
        // 只解析专用目录的单个文件，不提供文件内容或通用读文件能力。
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Export {
            endpoint: String,
            fingerprint: Option<String>,
            token: String,
        }
        read_json::<Export>(&self.0.join(file)).map(|export| AccessInfo {
            endpoint: export.endpoint,
            fingerprint: export.fingerprint,
            token: export.token,
        })
    }

    pub fn available(&self) -> io::Result<Vec<String>> {
        check_path(&self.0, true)?;
        let mut files: Vec<_> = fs::read_dir(&self.0)?
            .filter_map(|entry| {
                let name = entry.ok()?.file_name().into_string().ok()?;
                let access = self.access(&name).ok()?;
                (!contains_credential(&name, &access)).then_some(name)
            })
            .collect();
        files.sort();
        Ok(files)
    }

    fn registry(&self) -> io::Result<PathBuf> {
        check_path(&self.0, true)?;
        Ok(self.0.join(REGISTRY_DIR))
    }

    pub fn load(&self) -> io::Result<Vec<io::Result<(Uuid, SavedNode)>>> {
        let registry = match self.registry() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            other => other?,
        };
        load_records(&registry, false)
    }

    pub fn load_manual(&self) -> io::Result<Vec<io::Result<(Uuid, ManualNode)>>> {
        let registry = match self.registry() {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            other => other?,
        };
        match check_path(&registry, true) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
            other => other?,
        }
        load_records(&registry.join(MANUAL_DIR), true)
    }

    pub fn save(&self, id: Uuid, node: &SavedNode) -> io::Result<()> {
        write_record(&self.ensure_registry()?, id, node, false)
    }

    pub fn save_manual(&self, id: Uuid, node: &ManualNode) -> io::Result<()> {
        let directory = self.ensure_registry()?.join(MANUAL_DIR);
        #[cfg(windows)]
        let created = crate::private_windows::create_directory(&directory);
        #[cfg(not(windows))]
        let created = directory_builder().create(&directory);
        accept_existing(created)?;
        check_manual_directory(&directory)?;
        write_record(&directory, id, node, true)
    }

    pub fn read_manual(&self, id: Uuid) -> io::Result<ManualNode> {
        let directory = self.manual_directory()?;
        read_record(&directory.join(format!("{id}.json")), true)
    }

    pub fn remove(&self, id: Uuid, manual: bool) -> io::Result<()> {
        let directory = if manual {
            self.manual_directory()?
        } else {
            let registry = self.registry()?;
            check_path(&registry, true)?;
            registry
        };
        match fs::remove_file(directory.join(format!("{id}.json"))) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    fn ensure_registry(&self) -> io::Result<PathBuf> {
        let registry = self.registry()?;
        accept_existing(directory_builder().create(&registry))?;
        check_path(&registry, true)?;
        Ok(registry)
    }

    fn manual_directory(&self) -> io::Result<PathBuf> {
        let registry = self.registry()?;
        check_path(&registry, true)?;
        let directory = registry.join(MANUAL_DIR);
        check_manual_directory(&directory)?;
        Ok(directory)
    }
}

fn accept_existing(result: io::Result<()>) -> io::Result<()> {
    match result {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        result => result,
    }
}

fn load_records<T: DeserializeOwned>(
    directory: &Path,
    manual: bool,
) -> io::Result<Vec<io::Result<(Uuid, T)>>> {
    let checked = if manual {
        check_manual_directory(directory)
    } else {
        check_path(directory, true)
    };
    match checked {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(vec![]),
        other => other?,
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let filename = entry.file_name();
        let Some(id) = filename
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .and_then(|name| {
                Uuid::parse_str(name)
                    .ok()
                    .filter(|id| id.to_string() == name)
            })
        else {
            continue;
        };
        entries.push(read_record(&entry.path(), manual).map(|node| (id, node)));
    }
    Ok(entries)
}

fn write_record<T: Serialize>(
    directory: &Path,
    id: Uuid,
    node: &T,
    manual: bool,
) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    // 任何凭据字节写入前，先检查实际打开的临时文件权限；宽权限或替换目录时不落盘。
    if manual {
        check_manual_file(file.as_file())?;
    }
    let bytes = Zeroizing::new(serde_json::to_vec(node).map_err(|_| invalid())?);
    if bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    file.write_all(&bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(directory.join(format!("{id}.json")))
        .map_err(|err| err.error)?;
    Ok(())
}

fn check_manual_directory(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let file = crate::private_windows::open_directory(path)?;
        check_meta(&file.metadata()?, true)?;
        crate::private_windows::check(&file, true)
    }
    #[cfg(not(windows))]
    check_path(path, true)
}

fn check_manual_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    check_meta(&metadata, false)?;
    #[cfg(windows)]
    crate::private_windows::check(file, false)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(invalid());
        }
    }
    Ok(())
}

fn read_record<T: DeserializeOwned>(path: &Path, manual: bool) -> io::Result<T> {
    if !manual {
        return read_json(path);
    }
    check_path(path, false)?;
    #[cfg(windows)]
    let file = crate::private_windows::open_record(path)?;
    #[cfg(not(windows))]
    let file = File::open(path)?;
    check_manual_file(&file)?;
    parse_json(file)
}

pub fn valid_filename(file: &str) -> bool {
    // 排除目录、设备名、备用数据流及 Win32 尾随字符解释差异。
    let stem = file
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|n| {
                n.chars().count() == 1
                    && n.contains(|c: char| c.is_ascii_digit() || "¹²³".contains(c))
            })
        });
    !file.is_empty()
        && file.len() <= 240
        && file.trim() == file
        && file.to_ascii_lowercase().ends_with(".json")
        && !file.starts_with('.')
        && !reserved
        && !file.contains(|c: char| c.is_control() || "\\/:*?\"<>|".contains(c))
}

pub fn contains_credential(text: &str, access: &AccessInfo) -> bool {
    (!access.token.is_empty() && text.contains(&access.token))
        || access.fingerprint.as_deref().is_some_and(|pin| {
            !pin.is_empty()
                && text
                    .to_ascii_lowercase()
                    .contains(&pin.to_ascii_lowercase())
        })
}

pub fn valid_name(name: &str) -> bool {
    (1..=80).contains(&name.chars().count()) && !name.chars().any(char::is_control)
}

fn directory_builder() -> fs::DirBuilder {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    builder
}

fn invalid() -> io::Error {
    io::Error::from(io::ErrorKind::InvalidData)
}

fn check_path(path: &Path, directory: bool) -> io::Result<()> {
    check_meta(&fs::symlink_metadata(path)?, directory)
}

fn check_meta(meta: &fs::Metadata, directory: bool) -> io::Result<()> {
    #[cfg(windows)]
    let redirected = {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let redirected = meta.file_type().is_symlink();
    #[cfg(unix)]
    let shared = {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o077 != 0
    };
    #[cfg(not(unix))]
    let shared = false;
    let expected_type = if directory {
        meta.is_dir()
    } else {
        meta.is_file()
    };
    if !expected_type || redirected || shared {
        return Err(invalid());
    }
    Ok(())
}

fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    check_path(path, false)?;
    let file = File::open(path)?;
    check_meta(&file.metadata()?, false)?;
    parse_json(file)
}

fn parse_json<T: DeserializeOwned>(file: File) -> io::Result<T> {
    let mut bytes = Zeroizing::new(Vec::new());
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_BYTES {
        return Err(invalid());
    }
    let json = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    serde_json::from_slice(json).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_record_does_not_clobber_or_leave_a_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let imports = Imports::new(root.path().join("imports")).unwrap();
        imports.initialize().unwrap();
        let id = Uuid::new_v4();
        let mut record = ManualNode {
            name: "Original".into(),
            expected_node: "node-1".into(),
            access: AccessInfo {
                endpoint: "https://example.invalid".into(),
                fingerprint: None,
                token: "test-only-secret".into(),
            },
        };
        imports.save_manual(id, &record).unwrap();
        record.name = "Attempted replacement".into();
        assert_eq!(
            imports.save_manual(id, &record).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let directory = imports.manual_directory().unwrap();
        assert_eq!(fs::read_dir(&directory).unwrap().count(), 1);
        assert_eq!(imports.read_manual(id).unwrap().name, "Original");
        assert!(imports.available().unwrap().is_empty());
        assert!(imports.access(&format!("{id}.json")).is_err());
    }

    #[test]
    fn imports_only_connection_exports_from_designated_directory() {
        let root = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let imports = Imports::new(root.path().to_path_buf()).unwrap();
        for name in [
            "../node.json",
            "other/thing.json",
            "CON.json",
            "X:foo.json",
            "\\\\other\\path.json",
            "foo.txt",
        ] {
            assert!(!valid_filename(name), "{name}");
        }
        let fixture = |name, content: &[u8]| {
            let mut file = tempfile::NamedTempFile::new_in(root.path()).unwrap();
            file.write_all(content).unwrap();
            file.persist(root.path().join(name)).unwrap();
        };
        fixture(
            "Test node.json",
            br#"{"endpoint":"https://example.invalid:8080","token":"synthetic-token"}"#,
        );
        fixture(
            "unrelated.json",
            br#"{"endpoint":"https://example.invalid","token":"another-token","unrelated":true}"#,
        );
        assert_eq!(
            imports.access("Test node.json").unwrap().token,
            "synthetic-token"
        );
        assert!(imports.access("unrelated.json").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                root.path().join("Test node.json"),
                root.path().join("link.json"),
            )
            .unwrap();
            assert!(imports.access("link.json").is_err());
        }
        let id = Uuid::new_v4();
        imports
            .save(
                id,
                &SavedNode {
                    name: "Test node".into(),
                    file: "Test node.json".into(),
                    expected_node: "node-2".into(),
                },
            )
            .unwrap();
        let saved =
            fs::read_to_string(root.path().join(REGISTRY_DIR).join(format!("{id}.json"))).unwrap();
        assert!(!saved.contains("synthetic-token"));
        assert_eq!(imports.load().unwrap().pop().unwrap().unwrap().0, id);
        imports.remove(id, false).unwrap();
        assert!(imports.load().unwrap().is_empty());
        assert!(imports.access("Test node.json").is_ok());
    }
}
