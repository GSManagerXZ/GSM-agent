use super::*;
use anyhow::Result;
use std::fs;

#[test]
fn config_fields_keep_exact_lexemes_and_decline_lossy_documents() -> Result<()> {
    let text = r#"{"label":"\u4e2d文", "n":18446744073709551615, "more":[1.00, -0]}"#;
    validate_json(text)?;
    let fields = config_fields(text).unwrap();
    assert_eq!(fields[0], ("label".into(), r#""\u4e2d文""#.into()));
    assert_eq!(fields[1].1, "18446744073709551615");
    assert_eq!(fields[2].1, "[1.00, -0]");
    for raw in ["false", "[]", "{", r#"{"x":1,"\u0078":2}"#] {
        assert!(config_fields(raw).is_none());
    }
    for invalid in ["01", "{} {}", "", "{\"a\":}", "[1,]", "\"\\v\""] {
        assert!(
            matches!(validate_json(invalid), Err(ConfigError::InvalidArgument(_))),
            "accepted {invalid:?}"
        );
    }
    let max = format!("\"{}\"", "字".repeat((MAX_CONFIG_BYTES - 2) / 3));
    validate_json(&max)?;
    let exact = format!("{max}{}", " ".repeat(MAX_CONFIG_BYTES - max.len()));
    validate_json(&exact)?;
    assert!(validate_json(&(exact + " ")).is_err());
    Ok(())
}

#[test]
fn config_journal_recovers_or_preserves_a_later_manual_edit() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("config.json");
    fs::write(&path, "{\"old\":true}\n")?;
    let before = disk::read(&path)?.text;
    let candidate = r#"{"old":false}"#;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))?;
    }
    disk::prepare(&path, &before, candidate)?;
    disk::replace(&path, &before, candidate)?;
    disk::recover(&path)?;
    assert_eq!(fs::read_to_string(&path)?, before);
    assert!(!disk::has_pending(&path)?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o640);
    }
    let committed = disk::prepare(&path, &before, candidate)?;
    disk::replace(&path, &before, candidate)?;
    committed.commit(&path)?;
    disk::recover(&path)?;
    assert_eq!(fs::read_to_string(&path)?, candidate);
    disk::prepare(&path, candidate, &before)?;
    fs::write(&path, "[]")?;
    assert!(disk::replace(&path, candidate, &before).is_err());
    assert!(disk::recover(&path).is_err());
    assert_eq!(fs::read_to_string(&path)?, "[]");
    assert!(disk::has_pending(&path)?);
    Ok(())
}

#[cfg(unix)]
#[test]
fn config_rejects_file_and_directory_links() -> Result<()> {
    use std::os::unix::fs::symlink;
    let dir = tempfile::tempdir()?;
    let real = dir.path().join("real");
    fs::create_dir(&real)?;
    let original = real.join("config.json");
    fs::write(&original, "{}")?;
    let linked_dir = dir.path().join("linked");
    symlink(&real, &linked_dir)?;
    let linked_file = real.join("linked.json");
    symlink(&original, &linked_file)?;
    assert_eq!(disk::read(&original)?.text, "{}");
    assert!(disk::read(&linked_dir.join("config.json")).is_err());
    assert!(disk::read(&linked_file).is_err());
    assert!(disk::replace(&linked_file, "{}", "[]").is_err());
    assert_eq!(fs::read_to_string(original)?, "{}");
    Ok(())
}
