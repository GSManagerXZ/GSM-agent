use anyhow::{Context, Result, ensure};
use gsm_release_package::{
    Component, Package, PinnedPackage, SignatureStatus, Staged, build_public_key,
    policy::PluginPolicy,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env::consts::{ARCH, OS},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct ArchiveSelection {
    pub archive: PathBuf,
    pub archive_sha256: String,
    pub component_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsigned_policy_generation: Option<String>,
}

pub(crate) struct StagedPlugins {
    staged: Staged,
    digests: BTreeMap<String, String>,
    unsigned_generation: Option<String>,
}

pub(crate) fn ordinary_plugin(component: &Component) -> bool {
    component.kind == "plugin"
}

impl ArchiveSelection {
    pub fn stage(self, state: &Path) -> Result<StagedPlugins> {
        let (package, signature) =
            Package::open_classified_for(&self.archive, OS, ARCH, &build_public_key()?)?;
        ensure!(
            package.fingerprint() == self.archive_sha256,
            "原归档摘要与本次选择不符；请重新选择"
        );
        StagedPlugins::new(
            &package,
            signature,
            &self.component_ids,
            state,
            self.unsigned_policy_generation.as_deref(),
        )
    }
}

impl StagedPlugins {
    pub fn new(
        package: &PinnedPackage,
        signature: SignatureStatus,
        ids: &[String],
        state: &Path,
        expected_generation: Option<&str>,
    ) -> Result<Self> {
        ensure!(
            (1..=64).contains(&ids.len()),
            "一次必须选择 1 至 64 个插件组件"
        );
        let mut digests = BTreeMap::new();
        let mut ordinary = !gsm_release_package::maintenance::file_bundle(package.manifest());
        for id in ids {
            let component = package
                .manifest()
                .components
                .iter()
                .find(|item| item.id == *id && item.kind == "plugin")
                .context("所选项不是此发行包中的插件")?;
            ordinary &= ordinary_plugin(component);
            let digest = component.package_digest.clone().context("插件缺少摘要")?;
            ensure!(
                digests.insert(id.clone(), digest).is_none(),
                "重复选择插件组件"
            );
        }
        let unsigned_generation = if signature == SignatureStatus::Absent {
            let policy = PluginPolicy::for_state(state)?;
            if let Some(expected) = expected_generation {
                policy.require_generation(expected)?;
            }
            signature.require(policy.allow_unsigned(), ordinary)?;
            policy.unsigned_generation
        } else {
            ensure!(
                expected_generation.is_none(),
                "已验签的插件包与先前无签名判定不符"
            );
            None
        };
        package.verify_payloads()?;
        let staged = package.stage(&ids.iter().map(String::as_str).collect::<Vec<_>>())?;
        let result = Self {
            staged,
            digests,
            unsigned_generation,
        };
        result.authorize(state)?;
        Ok(result)
    }

    pub fn authorize(&self, state: &Path) -> Result<()> {
        if let Some(expected) = &self.unsigned_generation {
            PluginPolicy::for_state(state)?.require_generation(expected)?;
        }
        Ok(())
    }

    pub fn sources(&self) -> BTreeMap<PathBuf, String> {
        self.digests
            .iter()
            .map(|(id, digest)| (self.staged.path().join("plugins").join(id), digest.clone()))
            .collect()
    }
}
