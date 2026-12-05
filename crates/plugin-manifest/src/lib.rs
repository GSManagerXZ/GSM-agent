use anyhow::{Context, Result, ensure};
use semver::{Version, VersionReq};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub plugin_id: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub entry: String,
    pub ipc_major: u32,
    // 保留前六个字段的顺序；旧包摘要以原序列化字节为准。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supported_targets: Vec<Target>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<Dependency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version_requirement: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub os: String,
    pub arch: String,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Dependency {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_requirement: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum CompatibilityError {
    #[error("invalid plugin manifest: {message}")]
    InvalidMetadata { message: String },
    #[error("plugin package targets {package:?}, but this node is {actual:?}")]
    TargetMismatch { package: Target, actual: Target },
    #[error("plugin requires IPC major {required}, but this node uses {actual}")]
    IpcMismatch { required: u32, actual: u32 },
    #[error("plugin requires Agent {requirement}, but this node uses {actual}")]
    AgentVersionMismatch { requirement: String, actual: String },
}

impl Manifest {
    pub fn validate_metadata(&self) -> Result<()> {
        ensure!(
            valid_identifier(&self.plugin_id),
            "invalid plugin identifier"
        );
        ensure!(
            !self.version.is_empty()
                && self.version.len() <= 100
                && self
                    .version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b)),
            "invalid plugin version"
        );
        ensure!(
            valid_identifier(&self.entry) && !self.entry.ends_with('.'),
            "plugin entry must name a single regular file"
        );
        let package = self.target();
        ensure!(package.valid(), "invalid plugin package target");
        let mut targets = BTreeSet::new();
        for target in &self.supported_targets {
            ensure!(target.valid(), "invalid supported plugin target");
            ensure!(targets.insert(target), "duplicate supported plugin target");
        }
        ensure!(
            targets.is_empty() || targets.contains(&package),
            "package target is not in supportedTargets"
        );
        let mut deps = BTreeSet::new();
        for dependency in &self.dependencies {
            ensure!(
                valid_identifier(&dependency.id),
                "invalid dependency identifier"
            );
            ensure!(
                deps.insert(&dependency.id),
                "duplicate plugin dependency: {}",
                dependency.id
            );
            if let Some(requirement) = &dependency.version_requirement {
                VersionReq::parse(requirement).with_context(|| {
                    format!(
                        "invalid version requirement for dependency {}",
                        dependency.id
                    )
                })?;
            }
        }
        if let Some(requirement) = &self.agent_version_requirement {
            VersionReq::parse(requirement).context("invalid Agent version requirement")?;
        }
        Ok(())
    }

    pub fn target(&self) -> Target {
        Target {
            os: self.os.clone(),
            arch: self.arch.clone(),
        }
    }

    pub fn compatibility(
        &self,
        os: &str,
        arch: &str,
        agent_version: &str,
        ipc_major: u32,
    ) -> std::result::Result<(), CompatibilityError> {
        self.validate_metadata()
            .map_err(|error| CompatibilityError::InvalidMetadata {
                message: format!("{error:#}"),
            })?;
        if self.os != os || self.arch != arch {
            return Err(CompatibilityError::TargetMismatch {
                package: self.target(),
                actual: Target {
                    os: os.into(),
                    arch: arch.into(),
                },
            });
        }
        if self.ipc_major != ipc_major {
            return Err(CompatibilityError::IpcMismatch {
                required: self.ipc_major,
                actual: ipc_major,
            });
        }
        if let Some(requirement) = &self.agent_version_requirement
            && !dependency_version_matches(requirement, agent_version)
        {
            return Err(CompatibilityError::AgentVersionMismatch {
                requirement: requirement.clone(),
                actual: agent_version.into(),
            });
        }
        Ok(())
    }
}

impl Target {
    fn valid(&self) -> bool {
        valid_identifier(&self.os) && valid_identifier(&self.arch)
    }
}

pub fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 120
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
}

pub fn dependency_version_matches(requirement: &str, version: &str) -> bool {
    match (VersionReq::parse(requirement), Version::parse(version)) {
        (Ok(requirement), Ok(version)) => requirement.matches(&version),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = r#"{"pluginId":"demo.echo","version":"r1-old","os":"linux","arch":"x86_64","entry":"worker","ipcMajor":1}"#;

    #[test]
    fn old_manifest_stays_byte_identical() -> Result<()> {
        let manifest: Manifest = serde_json::from_str(OLD)?;
        assert_eq!(serde_json::to_string(&manifest)?, OLD);
        assert!(manifest.default_enabled.is_none());
        manifest.compatibility("linux", "x86_64", "0.1.0", 1)?;
        Ok(())
    }

    #[test]
    fn framework_range_uses_semver_and_does_not_replace_ipc() -> Result<()> {
        let mut manifest: Manifest = serde_json::from_str(OLD)?;
        manifest.agent_version_requirement = Some(">=0.3.0, <0.4.0".into());
        manifest.compatibility("linux", "x86_64", "0.3.0", 1)?;
        assert!(matches!(
            manifest.compatibility("linux", "x86_64", "0.3.5", 2),
            Err(CompatibilityError::IpcMismatch { .. })
        ));
        for version in ["0.2.9", "0.3.0-alpha.1", "0.3.1-rc.1", "0.4.0"] {
            assert!(matches!(
                manifest.compatibility("linux", "x86_64", version, 1),
                Err(CompatibilityError::AgentVersionMismatch { .. })
            ));
        }
        manifest.agent_version_requirement = Some(">=0.3.0-alpha.1, <0.4.0".into());
        manifest.compatibility("linux", "x86_64", "0.3.0-alpha.2", 1)?;
        manifest.agent_version_requirement = Some("invalid".into());
        assert!(matches!(
            manifest.compatibility("linux", "x86_64", "0.3.0", 1),
            Err(CompatibilityError::InvalidMetadata { .. })
        ));
        Ok(())
    }
}
