use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::net::IpAddr;
use uuid::Uuid;

pub fn id() -> String {
    Uuid::new_v4().simple().to_string()
}

pub fn host(address: &str) -> bool {
    address.parse::<IpAddr>().is_ok()
        || (address.len() <= 254
            && address.trim_end_matches('.').len() <= 253
            && address
                .strip_suffix('.')
                .unwrap_or(address)
                .split('.')
                .all(|label| {
                    (1..=63).contains(&label.len())
                        && !label.starts_with('-')
                        && !label.ends_with('-')
                        && label
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                }))
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Trust {
    System,
    CustomCa,
    EncryptionOnly,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub target_id: String,
    pub name: String,
    pub server_address: String,
    pub server_port: u16,
    #[serde(default)]
    pub token: String,
    pub tls_mode: Trust,
    #[serde(default)]
    pub ca_pem: String,
    #[serde(default)]
    pub server_name: String,
    pub expected_revision: Option<String>,
}
impl Target {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            host(&self.server_address) && (self.server_name.is_empty() || host(&self.server_name)),
            "服务端地址或证书名称无效，请填写主机名或 IP，不含端口或协议"
        );
        ensure!(
            self.server_port != 0
                && !self.name.trim().is_empty()
                && self.name.len() <= 256
                && !self.name.contains(char::is_control),
            "请核对名称和控制端口"
        );
        ensure!(
            self.token.trim() == self.token && self.token.len() <= 16384,
            "FRP 文件令牌会去掉首尾空白，请核对令牌边界和长度后保存"
        );
        if self.tls_mode == Trust::CustomCa {
            ensure!(
                self.ca_pem.len() <= 131072
                    && self
                        .ca_pem
                        .trim()
                        .starts_with("-----BEGIN CERTIFICATE-----")
                    && self.ca_pem.trim().ends_with("-----END CERTIFICATE-----")
                    && !self.ca_pem.contains("PRIVATE KEY"),
                "请提供 PEM 格式的受信 CA 公共证书，不能包含私钥"
            );
        } else {
            ensure!(
                self.ca_pem.is_empty(),
                "只有自定义 CA 模式能使用 caPem，请核对 TLS 模式"
            );
        }
        Ok(())
    }
    pub fn view(&self, rev: &str, obs: &Observation) -> Value {
        let mut v = json!({"providerId":"frp","targetId":self.target_id,"name":self.name,"serverAddress":format!("{}***",&self.server_address[..1]),"serverPort":self.server_port,"tlsMode":self.tls_mode,"revision":rev,"warning":if self.tls_mode==Trust::EncryptionOnly {"仅加密、未验证服务端身份"}else{""}});
        obs.merge(&mut v);
        v
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    Tcp,
    Udp,
}
impl Protocol {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Mapping {
    pub tunnel_id: String,
    pub target_id: String,
    pub target_revision: String,
    pub protocol: Protocol,
    pub local_address: String,
    pub local_port: u16,
    pub public_port: u16,
}
impl Mapping {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.local_port != 0 && self.public_port != 0 && host(&self.local_address),
            "请核对本机主机名或 IP 和 1–65535 的端口"
        );
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tunnel {
    #[serde(flatten)]
    pub mapping: Mapping,
    pub enabled: bool,
    pub deleting: bool,
    pub revision: String,
    pub request_id: String,
}
impl Tunnel {
    pub fn view(&self, obs: &Observation) -> Value {
        let mut v = json!(self);
        v["providerId"] = json!("frp");
        obs.merge(&mut v);
        v
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub state: &'static str,
    pub reason: String,
    pub generation: String,
    pub observed_at: String,
}
impl Observation {
    pub fn new(state: &'static str, reason: impl Into<String>, generation: &str) -> Self {
        Self {
            state,
            reason: reason.into(),
            generation: generation.into(),
            observed_at: chrono::Utc::now().to_rfc3339(),
        }
    }
    pub fn pending() -> Self {
        Self::new("pending", "等待核对本地运行状态", "")
    }
    fn merge(&self, v: &mut Value) {
        v.as_object_mut()
            .unwrap()
            .extend(json!(self).as_object().unwrap().clone());
    }
}

pub enum Change {
    Create(Mapping),
    Switch(String, String, bool),
    Delete(String, String),
}
impl Change {
    pub fn tunnel_id(&self) -> &str {
        match self {
            Self::Create(m) => &m.tunnel_id,
            Self::Switch(id, ..) | Self::Delete(id, ..) => id,
        }
    }
}
