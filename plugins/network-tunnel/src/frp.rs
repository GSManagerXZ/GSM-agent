use crate::{install, model::*, process, store::publish};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use http_body_util::{BodyExt, Empty, Limited};
use hyper::{Request, body::Bytes, client::conn::http1};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    net::TcpListener,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    net::TcpStream,
    process::Child,
    sync::watch,
    time::timeout,
};

pub fn capabilities() -> serde_json::Value {
    json!({"providerId":"frp","protocols":["tcp","udp"],"requiresClient":true,"requiresTarget":true,"platforms":["windows-x86_64","linux-x86_64"]})
}
fn hash(id: &str) -> String {
    hex::encode(Sha256::digest(id))
}
fn name(node: &str, id: &str) -> String {
    format!("gsm-{node}-{}", hash(id))
}

struct Control {
    port: u16,
    password: String,
}
impl Control {
    fn config(&self, node: &str, t: &Target, rows: &[Tunnel]) -> Result<String> {
        let mut data = json!({"serverAddr":t.server_address,"serverPort":t.server_port,"loginFailExit":false,
            "log":{"to":"console","level":"info","disablePrintColor":true},
            "webServer":{"addr":"127.0.0.1","port":self.port,"user":"gsm","password":self.password},
            "transport":{"tls":{"enable":true,"useSystemCa":t.tls_mode==Trust::System,"serverName":if t.server_name.is_empty(){&t.server_address}else{&t.server_name}}},
            "proxies":rows.iter().filter(|r|r.enabled).map(|r|{let m=&r.mapping;json!({"name":name(node,&m.tunnel_id),"type":m.protocol,"localIP":m.local_address,"localPort":m.local_port,"remotePort":m.public_port})}).collect::<Vec<_>>()});
        // FRP 解析 TOML 前会执行模板展开。凭据只走文件源，不成为模板或配置回读内容。
        if !t.token.is_empty() {
            data["auth"] =
                json!({"method":"token","tokenSource":{"type":"file","file":{"path":"token"}}});
        }
        if t.tls_mode == Trust::CustomCa {
            data["transport"]["tls"]["trustedCaFile"] = json!("ca.pem");
        }
        toml::to_string(&data).context("生成 FRP 配置失败，请核对客户端版本")
    }
    async fn get(&self, path: &str) -> Result<Bytes> {
        timeout(Duration::from_secs(2), async {
            let io = TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, self.port)).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(io)).await?;
            let request = Request::get(path)
                .header("Host", format!("127.0.0.1:{}", self.port))
                .header(
                    "Authorization",
                    format!(
                        "Basic {}",
                        STANDARD.encode(format!("gsm:{}", self.password))
                    ),
                )
                .header("Connection", "close")
                .body(Empty::<Bytes>::new())?;
            let read = async {
                let response = sender.send_request(request).await?;
                ensure!(
                    response.status().as_u16() == 200,
                    "客户端控制接口返回 {}，请核对配置与运行代次",
                    response.status().as_u16()
                );
                let body = Limited::new(response.into_body(), 2 * 1024 * 1024)
                    .collect()
                    .await
                    .map_err(|_| anyhow::anyhow!("客户端回执过大或不完整"))?;
                Ok::<_, anyhow::Error>(body.to_bytes())
            };
            tokio::pin!(read);
            tokio::select! {r=&mut read=>r,r=connection=>{r?;read.await}}
        })
        .await
        .context("客户端控制接口超时，请稍后核对")?
    }
}
#[derive(Deserialize)]
struct Status {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    err: String,
    local_addr: String,
    remote_addr: String,
}
#[derive(Clone, Copy, Default)]
struct Events {
    admin: bool,
    login: bool,
    error: Option<&'static str>,
}
impl Events {
    fn parse(&mut self, line: &str) {
        // 仅接受服务模块的正向事件，不依赖源码行号，不转发上游文本。
        let Some((prefix, message)) = line.split_once("[client/service.go:") else {
            return;
        };
        let Some((_, message)) = message.split_once("] ") else {
            return;
        };
        if prefix.ends_with("[I] ") {
            if message.starts_with("admin server listen on 127.0.0.1:") {
                self.admin = true;
            }
            if message.contains("login to server success, get run id [") && message.ends_with(']') {
                self.login = true;
                self.error = None;
            }
            if message.ends_with("try to connect to server...") {
                self.login = false;
            }
        }
        if prefix.ends_with("[W] ") && message.contains("connect to server error:") {
            self.login = false;
            self.error = Some(
                if line.contains("token in login") || line.contains("authentication") {
                    "上游拒绝认证，请核对令牌"
                } else if line.contains("x509:") || line.contains("tls:") {
                    "TLS 握手或证书校验失败，请核对信任链和证书名称"
                } else if line.contains("dial tcp") || line.contains("timeout") {
                    "连接上游失败，请核对地址、端口和网络"
                } else {
                    "上游未接受登录，请核对认证和协议"
                },
            );
        }
    }
}
pub struct Client {
    child: Child,
    events: watch::Receiver<Events>,
    control: Control,
    config: String,
    generation: String,
    dir: tempfile::TempDir,
}
pub struct Snapshot {
    pub target: Observation,
    pub rows: BTreeMap<String, Observation>,
}
impl Snapshot {
    pub fn stopped(rows: &[Tunnel], generation: &str) -> Self {
        Self {
            target: Observation::new("offline", "没有启用的隧道，客户端已停止", generation),
            rows: rows
                .iter()
                .map(|r| (r.mapping.tunnel_id.clone(), revoked(generation)))
                .collect(),
        }
    }
}
fn revoked(generation: &str) -> Observation {
    Observation::new("disabled", "本地代理已撤销，未确认上游端口释放", generation)
}
fn classify(node: &str, row: &Tunnel, status: &[Status], generation: &str) -> Observation {
    let m = &row.mapping;
    let proxy = name(node, &m.tunnel_id);
    let mut found = status.iter().filter(|s| s.name == proxy);
    let Some(s) = found.next() else {
        return if row.enabled {
            Observation::new("pending", "等待上游注册", generation)
        } else {
            revoked(generation)
        };
    };
    if !row.enabled {
        return Observation::new("pending", "正在核对本地撤销", generation);
    }
    let local = if m.local_address.contains(':') {
        format!("[{}]:{}", m.local_address, m.local_port)
    } else {
        format!("{}:{}", m.local_address, m.local_port)
    };
    if found.next().is_some() || s.kind != m.protocol.label() || s.local_addr != local {
        return Observation::new("unknown", "代理身份或本机目标不一致，请核对", generation);
    }
    match s.status.as_str() {
        "running"
            if s.err.is_empty()
                && s.remote_addr
                    .rsplit_once(':')
                    .is_some_and(|(_, p)| p.parse() == Ok(m.public_port)) =>
        {
            Observation::new("online", "上游已注册，未探测游戏可达性", generation)
        }
        "start error" | "check failed" => Observation::new(
            "error",
            if s.err.contains("port already used") || s.err.contains("address already in use") {
                "公网端口已占用，请核对原映射"
            } else if s.err.contains("port not allowed") {
                "上游不允许该公网端口"
            } else {
                "上游拒绝代理或本地检查失败，请核对端口和上游配置"
            },
            generation,
        ),
        "new" | "wait start" => Observation::new("pending", "等待注册回执", generation),
        _ => Observation::new("unknown", "代理状态或公网端口尚未核实", generation),
    }
}

pub fn lease_path(root: &Path, key: &str) -> PathBuf {
    root.join(format!("{}.lease", hash(key)))
}
fn prepare(
    root: &Path,
    node: &str,
    t: &Target,
    rows: &[Tunnel],
) -> Result<(Control, String, tempfile::TempDir)> {
    let control = Control {
        port: TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port(),
        password: id(),
    };
    let config = control.config(node, t, rows)?;
    let dir = tempfile::Builder::new()
        .prefix("run-")
        .rand_bytes(20)
        .tempdir_in(root)?;
    if !t.token.is_empty() {
        publish(&dir.path().join("token"), t.token.as_bytes())?;
    }
    if t.tls_mode == Trust::CustomCa {
        publish(&dir.path().join("ca.pem"), t.ca_pem.as_bytes())?;
    }
    publish(&dir.path().join("frpc.toml"), config.as_bytes())?;
    Ok((control, config, dir))
}
pub async fn preflight(
    root: &Path,
    image: &install::Image,
    node: &str,
    groups: &[(Target, Vec<Tunnel>)],
) -> Result<()> {
    let exe = image.path(root)?;
    ensure!(image.available(root).await?, "候选文件已变化，不执行");
    let version = process::check(&exe, root, &["--version"])
        .await
        .context("核对 frpc 版本失败")?;
    ensure!(
        std::str::from_utf8(&version)?.trim() == image.release.version,
        "候选程序报告的版本和发行标签不符"
    );
    if groups.is_empty() {
        // 无配置首装也验证本驱动要求的 TLS、认证和控制字段；verify 不发起连接。
        let sample = Target {
            target_id: id(),
            name: String::new(),
            server_address: std::net::Ipv4Addr::LOCALHOST.to_string(),
            server_port: TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?
                .local_addr()?
                .port(),
            token: id(),
            tls_mode: Trust::System,
            server_name: String::new(),
            ca_pem: String::new(),
            expected_revision: None,
        };
        let (_, _, dir) = prepare(root, node, &sample, &[])?;
        process::check(&exe, dir.path(), &["verify", "-c", "frpc.toml"])
            .await
            .context("候选不兼容 FRP 控制或认证配置")?;
    }
    for (target, rows) in groups {
        let (_, _, dir) = prepare(root, node, target, rows)?;
        process::check(&exe, dir.path(), &["verify", "-c", "frpc.toml"])
            .await
            .context("核对 frpc 配置失败")?;
    }
    Ok(())
}
impl Client {
    pub async fn start(
        root: &Path,
        node: &str,
        t: &Target,
        rows: &[Tunnel],
        image: &install::Image,
    ) -> Result<Self> {
        let lease = process::lease(&lease_path(root, &t.target_id))?;
        ensure!(
            image.available(root).await?,
            "缺少已校验的 frpc，请先安装客户端"
        );
        let (control, config, dir) = prepare(root, node, t, rows)?;
        let mut child = process::launch(&image.path(root)?, dir.path(), lease)?;
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let (tx, events) = watch::channel(Events::default());
        tokio::spawn(async move {
            while let Ok(Some(line)) = lines.next_line().await {
                tx.send_modify(|e| e.parse(&line));
            }
        });
        Ok(Self {
            child,
            events,
            control,
            config,
            generation: id(),
            dir,
        })
    }
    pub fn exited(&mut self) -> Result<bool> {
        Ok(self.child.try_wait()?.is_some())
    }
    pub async fn stop(&mut self) -> Result<String> {
        if !self.exited()? {
            self.child
                .kill()
                .await
                .context("未确认客户端退出，请按原号核对")?;
        }
        Ok(self.generation.clone())
    }
    pub async fn snapshot(&mut self, node: &str, t: &Target, rows: &[Tunnel]) -> Result<Snapshot> {
        ensure!(
            !self.exited()?,
            "frpc 已退出，请检查客户端、控制端口或 TLS 配置"
        );
        let event = *self.events.borrow();
        let gen_id = &self.generation;
        if !event.admin {
            return Ok(Snapshot {
                target: Observation::new("pending", "等待本地控制接口", gen_id),
                rows: rows
                    .iter()
                    .map(|r| (r.mapping.tunnel_id.clone(), Observation::pending()))
                    .collect(),
            });
        }
        let cfg = self.control.config(node, t, rows)?;
        if self.config != cfg {
            publish(&self.dir.path().join("frpc.toml"), cfg.as_bytes())?;
            // 发出后可能丢回执，不能再用旧缓存判定下一次变更无需重载。
            self.config.clear();
            self.control.get("/api/reload?strictConfig=true").await?;
            self.config = cfg;
        }
        let data = self.control.get("/api/status").await?;
        let groups: BTreeMap<String, Vec<Status>> = serde_json::from_slice(&data)
            .map_err(|_| anyhow::anyhow!("客户端状态格式不兼容，请核对锁定版本"))?;
        ensure!(groups.iter().all(|(k,v)|matches!(k.as_str(),"tcp"|"udp") && v.iter().all(|s|s.kind==*k)),"代理协议回执不一致，请核对客户端");
        let statuses = groups.into_values().flatten().collect::<Vec<_>>();
        let event = *self.events.borrow();
        let target = if event.login {
            Observation::new("online", "已核实 frpc 登录", gen_id)
        } else if let Some(reason) = event.error {
            Observation::new(
                if reason.starts_with("连接") {
                    "offline"
                } else {
                    "error"
                },
                reason,
                gen_id,
            )
        } else {
            Observation::new("pending", "等待登录回执", gen_id)
        };
        let rows = rows
            .iter()
            .map(|r| {
                let obs = if r.enabled && !event.login {
                    target.clone()
                } else {
                    classify(node, r, &statuses, gen_id)
                };
                (r.mapping.tunnel_id.clone(), obs)
            })
            .collect();
        Ok(Snapshot { target, rows })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn login_needs_positive_event_and_does_not_depend_on_line_number() {
        let mut e = Events::default();
        e.parse("[I] [client/service.go:9] admin server listen on 127.0.0.1:123");
        assert!(e.admin && !e.login);
        e.parse(
            "[W] [client/service.go:100] connect to server error: token in login doesn't match",
        );
        assert!(!e.login && e.error.is_some());
        e.parse("[I] [client/service.go:105] [r] login to server success, get run id [r]");
        assert!(e.login);
        e.parse("[I] [client/service.go:8] try to connect to server...");
        assert!(!e.login);
    }
    #[test]
    fn proxy_receipt_requires_node_mapping_protocol_and_port() {
        let row = Tunnel {
            mapping: Mapping {
                target_id: "t".into(),
                target_revision: id(),
                tunnel_id: "same".into(),
                local_address: "::1".into(),
                local_port: 22,
                public_port: 44,
                protocol: Protocol::Tcp,
            },
            enabled: true,
            deleting: false,
            revision: id(),
            request_id: id(),
        };
        let mut status = Status {
            name: name("a", "same"),
            kind: "tcp".into(),
            status: "running".into(),
            err: String::new(),
            local_addr: "[::1]:22".into(),
            remote_addr: "server:44".into(),
        };
        let check =
            |node: &str, s: &Status| classify(node, &row, std::slice::from_ref(s), "g").state;
        assert_eq!(check("a", &status), "online");
        assert_ne!(check("b", &status), "online");
        status.remote_addr = "server:45".into();
        assert_eq!(check("a", &status), "unknown");
        status.status = "start error".into();
        status.err = "port not allowed".into();
        assert_eq!(check("a", &status), "error");
        status.kind = "udp".into();
        assert_eq!(check("a", &status), "unknown");
    }
    #[test]
    fn no_token_or_template_in_config() -> Result<()> {
        let mut t: Target = serde_json::from_value(
            json!({"targetId":"example","name":"配置","serverAddress":"localhost","serverPort":4321,"tlsMode":"system","token":"{{ .Envs.SECRET }}"}),
        )?;
        t.validate()?;
        let control = Control {
            port: 3456,
            password: id(),
        };
        let cfg = control.config("node", &t, &[])?;
        assert!(
            !cfg.contains("SECRET")
                && cfg.contains("tokenSource")
                && cfg.contains("useSystemCa = true")
        );
        t.server_address = "host\n{{.Envs.X}}".into();
        assert!(t.validate().is_err());
        Ok(())
    }
}
