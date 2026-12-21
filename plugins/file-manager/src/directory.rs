//! 面板储存目录归属；节点只签发真实对象证据，并执行带原证据的条件清理。
use crate::management::{action, fs_error, response, valid_path};
use gsm_file_access::{Access, DirectoryBinding};
use gsm_plugin_sdk::{Action, CallCode, CallError, Object};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const REMOVE: &str = "file.removeBoundDirectory";
pub(crate) const REMOVE_SUBMIT: &str = "file.removeBoundDirectory.submit";
pub(crate) const RESOLVE: &str = "file.resolveDirectory";
pub(crate) const CREATE: &str = "file.createBoundDirectory";
pub(crate) const CAPABILITIES: &str = "file.directoryCapabilities";

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum View {
    #[default]
    File,
    Host,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PathInput {
    path: String,
    #[serde(default)]
    view: View,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Remove {
    node_id: Uuid,
    expected: DirectoryBinding,
    confirm: bool,
}
impl Remove {
    pub(crate) fn parse(node: Uuid, input: &Object) -> Result<Self, CallError> {
        let req: Self = decode(input)?;
        if req.node_id != node
            || !req.confirm
            || !req.expected.can_remove
            || req.expected.proof.identity.is_empty()
            || req.expected.proof.identity.len() > 256
            || req
                .expected
                .proof
                .birth
                .as_ref()
                .is_none_or(|birth| birth.is_empty() || birth.len() > 128)
            || req.expected.generation.is_empty()
            || req.expected.generation.len() > 128
        {
            return Err(CallError::invalid(
                "清理需要本节点已确认的目录归属、原授权代次及 confirm=true",
            ));
        }
        valid_path(&req.expected.file_path)?;
        valid_path(&req.expected.host_path)?;
        Ok(req)
    }

    pub(crate) fn verify(&self, access: &Access) -> Result<(), CallError> {
        let current = access
            .bind_directory(
                &self.expected.file_path,
                &self.expected.generation,
                false,
                false,
            )
            .map_err(fs_error)?;
        if current != self.expected {
            return Err(CallError::invalid(
                "原目录路径、对象或文件授权已变化，未清理",
            ));
        }
        Ok(())
    }
    pub(crate) fn execute(self, access: &Access) -> Result<Object, CallError> {
        self.verify(access)?;
        let removed = access
            .remove_bound_directory(
                &self.expected.file_path,
                &self.expected.generation,
                &self.expected.proof,
            )
            .map_err(fs_error)?;
        Ok(response(
            json!({"nodeId":self.node_id,"expected":self.expected,"removed":removed}),
        ))
    }
}

pub(crate) fn query(
    access: &Access,
    node: Uuid,
    name: &str,
    input: &Object,
) -> Result<Object, CallError> {
    let generation = access.generation().map_err(fs_error)?;
    if name == CAPABILITIES {
        if !input.is_empty() {
            return Err(CallError::invalid("目录能力查询不接受参数"));
        }
        let bound = access
            .bound_cleanup_available(&generation)
            .map_err(fs_error)?;
        let clone = access.clone_version(&generation).map_err(fs_error)?;
        return Ok(response(
            json!({"nodeId":node,"generation":generation,"bindingVersion":if bound {1} else {0},"cloneVersion":if clone {1} else {0}}),
        ));
    }
    let input: PathInput = decode(input)?;
    let binding = access
        .bind_directory(
            valid_path(&input.path)?,
            &generation,
            name == CREATE,
            matches!(input.view, View::Host),
        )
        .map_err(|e| {
            let mut fault = fs_error(e);
            if matches!(fault.code, CallCode::NotFound) && name == RESOLVE {
                fault.message = format!(
                    "未能在当前文件授权和宿主命名空间中核实目录：{}",
                    fault.message
                );
            }
            fault
        })?;
    Ok(response(
        json!({"nodeId":node,"canonicalHostPath":binding.host_path,"binding":binding}),
    ))
}

fn decode<T: serde::de::DeserializeOwned>(input: &Object) -> Result<T, CallError> {
    serde_json::from_value(Value::Object(input.clone()))
        .map_err(|e| CallError::invalid(format!("目录参数无效：{e}")))
}

pub(crate) fn binding_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["filePath","hostPath","generation","proof","canRemove"],"properties":{
        "filePath":{"type":"string"},"hostPath":{"type":"string"},"generation":{"type":"string"},
        "canRemove":{"type":"boolean"},"proof":{"type":"object","required":["identity","birth"],"properties":{"identity":{"type":"string"},"birth":{"type":["string","null"]}}}
    }})
}

pub(crate) fn actions() -> Vec<Action> {
    let binding = binding_schema();
    let remove = |name: &str, output| Action {
        name: name.into(),
        input_schema: response(
            json!({"type":"object","additionalProperties":false,"required":["nodeId","expected","confirm"],
            "properties":{"nodeId":{"type":"string","format":"uuid"},"expected":binding,"confirm":{"const":true}}}),
        ),
        output_schema: response(output),
    };
    let path = |name: &str| {
        action(
            name,
            &[("path", "string"), ("view", "string")],
            &["path"],
            json!({"nodeId":{"type":"string"},"canonicalHostPath":{"type":"string"},"binding":binding}),
        )
    };
    vec![
        action(
            CAPABILITIES,
            &[],
            &[],
            json!({"nodeId":{"type":"string"},"generation":{"type":"string"},"bindingVersion":{"type":"integer"},"cloneVersion":{"type":"integer"}}),
        ),
        path(RESOLVE),
        path(CREATE),
        remove(
            REMOVE_SUBMIT,
            json!({"type":"object","properties":{"taskId":{"type":"string"}}}),
        ),
        remove(
            REMOVE,
            json!({"type":"object","properties":{"nodeId":{"type":"string"},"expected":binding,"removed":{"type":"integer"}}}),
        ),
    ]
}
