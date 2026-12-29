use super::*;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Library {
    schema_version: u32,
    pub(super) library_id: Uuid,
    pub(super) edition: String,
}

impl Fs<'_> {
    pub(super) fn library(&self) -> Result<Option<Library>> {
        let marker = format!("{}/library.json", self.req.root());
        if self.entry(&marker)?.is_none() {
            return Ok(None);
        }
        let lib: Library = serde_json::from_slice(&self.small(&marker)?)?;
        ensure!(lib.schema_version == 1, "存档库格式不受支持");
        Ok(Some(lib))
    }
    pub fn ensure_library(&self) -> Result<Uuid> {
        let r = self.req;
        let root = r.root();
        if r.instance_id.is_some() {
            self.mkdir(BACKUPS)?;
        }
        self.mkdir(&root)?;
        let id = if let Some(lib) = self.library()? {
            ensure!(
                lib.edition == r.edition && r.library_id.is_none_or(|x| x == lib.library_id),
                "库编号或版别不匹配"
            );
            lib.library_id
        } else {
            ensure!(
                matches!(r.operation.as_str(), "pack" | "normalize") && !self.has_items()?,
                "缺少存档库标识，禁止接管既有存档"
            );
            let id = r.library_id.context("缺少 libraryId")?;
            self.write_json(
                &format!("{root}/library.json"),
                &json!({"schemaVersion":1,"edition":r.edition,"libraryId":id}),
            )?;
            id
        };
        for name in ["items", "exports", "txn", "trash"] {
            if name != "exports" || r.instance_id.is_none() {
                self.mkdir(&format!("{root}/{name}"))?;
            }
        }
        Ok(id)
    }
    fn has_items(&self) -> Result<bool> {
        let p = format!("{}/items", self.req.root());
        Ok(self.directory(&p)? && !self.access.list(&p, self.generation(), None, 1)?.is_empty())
    }
    fn properties(&self) -> Result<(String, &'static str, String)> {
        let bedrock = self.req.bedrock();
        let mut rev = String::new();
        if let Some(e) = self.entry("server.properties")? {
            let data = self.small("server.properties")?;
            ensure!(
                self.stat("server.properties")?.revision == e.revision,
                "配置读取期间发生变化"
            );
            rev = hex::encode(Sha256::digest(&data));
            if let Some(level) = properties::parse(std::str::from_utf8(&data)?, bedrock)? {
                return Ok((level, "properties", rev));
            }
        }
        Ok((
            if bedrock { "Bedrock level" } else { "world" }.into(),
            "default",
            rev,
        ))
    }
    pub fn current(&self) -> Result<String> {
        let level = self.properties()?.0;
        properties::safe(&level)?;
        ensure!(
            self.req
                .expected_level_name
                .as_ref()
                .is_none_or(|x| x == &level),
            "当前 level-name 与预期不符"
        );
        Ok(level)
    }
    pub fn targets(&self, level: &str) -> Result<Vec<(String, String)>> {
        properties::safe(level)?;
        let mut out = vec![];
        let roles: &[&str] = match self.req.layout_hint.as_str() {
            "bedrock" => &["worlds/world"],
            "split" => &["world", "world_nether", "world_the_end"],
            _ => &["world"],
        };
        for role in roles {
            let path = target(role, level);
            if self.directory(&path)? {
                out.push((role.to_string(), path));
            }
        }
        Ok(out)
    }
    /// Verify at most one page of `items/`. Returns the page plus the cursor
    /// to continue from; an empty cursor means the listing ended. Entries past
    /// any library size are reached by advancing the cursor, never by failing.
    fn items(
        &self,
        library: Option<Uuid>,
        after: Option<&str>,
        limit: usize,
    ) -> Result<(Vec<Value>, String)> {
        let mut result = vec![];
        let base = format!("{}/items", self.req.root());
        if !self.directory(&base)? {
            return Ok((result, String::new()));
        }
        if self.req.instance_id.is_some()
            && let Some(id) = self.req.save_id
        {
            if self.directory(&format!("{base}/{id}"))? {
                result.push(self.inspect_backup(id, library)?);
            }
            return Ok((result, String::new()));
        }
        let list = self.access.list(&base, self.generation(), after, limit)?;
        let mut last = String::new();
        for e in &list {
            last.clone_from(&e.name);
            let Ok(id) = Uuid::parse_str(&e.name) else {
                continue;
            };
            if e.kind != EntryKind::Directory || id.to_string() != e.name {
                continue;
            }
            if self.req.instance_id.is_some() {
                result.push(self.inspect_backup(id, library)?);
                continue;
            }
            let p = format!("{base}/{id}");
            let zip = self
                .entry(&format!("{p}/world.zip"))?
                .filter(|e| e.kind == EntryKind::File);
            let size = zip.as_ref().map_or(0, |z| z.size);
            let valid = self
                .small(&format!("{p}/meta.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|v| {
                    v["schemaVersion"] == 1
                        && v["saveId"] == id.to_string()
                        && library.is_some_and(|l| v["libraryId"] == l.to_string())
                        && v["edition"] == self.req.edition
                        && v["sizeBytes"] == size
                        && size > 0
                        && size <= tree::MAX_BYTES
                        && v["sha256"].as_str().is_some_and(valid_sha)
                        && v["unpackedBytes"]
                            .as_u64()
                            .is_some_and(|n| n <= tree::MAX_BYTES)
                        && v["originalLevel"]
                            .as_str()
                            .is_some_and(|x| properties::safe(x).is_ok())
                        && matches!(v["layout"].as_str(), Some("single" | "split" | "bedrock"))
                });
            result.push(
                json!({"saveId":id,"zipExists":zip.is_some(),"sizeBytes":size,"metaValid":valid}),
            );
        }
        let next = if list.len() == limit {
            last
        } else {
            String::new()
        };
        Ok((result, next))
    }
    pub fn inspect(&self) -> Result<Value> {
        let (mut level, mut source, mut rev) = (String::new(), "invalid", String::new());
        let mut roles = Vec::new();
        let mut exists = false;
        let status = (|| -> Result<()> {
            if self.req.instance_id.is_some() {
                source = "directories";
                return Ok(());
            }
            (level, source, rev) = self.properties()?;
            for (role, _path) in self.targets(&level)? {
                if !role.ends_with("_nether") && !role.ends_with("_the_end") {
                    exists = true;
                }
                roles.push(role);
            }
            ensure!(exists || roles.is_empty(), "存在孤立附属维度");
            Ok(())
        })();
        let problem = if let Err(e) = status {
            source = "invalid";
            format!("{e:#}")
        } else {
            String::new()
        };
        let library = self.library();
        let conflict = library.is_err()
            || library.as_ref().is_ok_and(|x| {
                x.as_ref().is_some_and(|x| {
                    x.edition != self.req.edition
                        || self.req.library_id.is_some_and(|i| i != x.library_id)
                })
            });
        let lib = library.ok().flatten();
        let id = lib.as_ref().map(|l| l.library_id);
        let (items, scanned, cursor) = if self.req.include_items.unwrap_or(false)
            || self.req.instance_id.is_some() && self.req.save_id.is_some()
        {
            let limit = self.req.items_limit.unwrap_or(ITEMS_PAGE) as usize;
            let (items, next) = self.items(
                id,
                self.req.items_cursor.as_deref().filter(|x| !x.is_empty()),
                limit,
            )?;
            (items, true, next)
        } else {
            // Default inspect never scans the library so any library size
            // returns in bounded time and pendingOps stay reachable.
            (Vec::new(), false, String::new())
        };
        let pending = self.pending()?;
        Ok(
            json!({"levelName":level,"levelSource":source,"levelProblem":problem,"propertiesRevision":rev,"targetExists":exists,"targetRoles":roles,"targetBytes":0,
        "library":{"exists":lib.is_some()||conflict,"libraryId":id,"edition":lib.map(|l|l.edition),"conflict":conflict||id.is_none()&&self.has_items()?},"items":items,"itemsScanned":scanned,"nextItemsCursor":cursor,"pendingOps":pending}),
        )
    }
}
pub(super) fn target(role: &str, level: &str) -> String {
    if role == "worlds/world" {
        format!("worlds/{level}")
    } else {
        format!("{level}{}", &role[5..])
    }
}
