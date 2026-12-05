use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    #[default]
    Https,
    Plaintext,
}

impl Transport {
    pub fn is_https(&self) -> bool {
        *self == Self::Https
    }

    pub fn scheme(self) -> &'static str {
        match self {
            Self::Https => "https",
            Self::Plaintext => "http",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Https => "HTTPS（TLS）",
            Self::Plaintext => "HTTP（gRPC 明文）",
        }
    }

    pub fn validate_network(self, listen: SocketAddr, advertise: Option<&str>) -> Result<()> {
        ensure!(listen.port() != 0, "请选择一个固定的非零端口");
        let scheme = self.scheme();
        ensure!(
            !listen.ip().is_unspecified() || advertise.is_some(),
            "监听所有网卡时需要填写客户端实际可访问的 {scheme}:// 接入地址"
        );
        if let Some(text) = advertise {
            let uri: http::Uri = text
                .parse()
                .with_context(|| format!("接入地址应为 {scheme}://主机名:端口"))?;
            let authority = uri.authority().context("接入地址缺少主机名或 IP")?;
            ensure!(
                uri.scheme_str() == Some(scheme) && text.starts_with(&format!("{scheme}://")),
                "所选管理传输要求 {scheme}:// 接入地址；请重新填写，或输入 - 清空原地址"
            );
            let host = authority.host();
            ensure!(
                !host.is_empty()
                    && !authority.as_str().contains('@')
                    && (authority.as_str() == host
                        || authority.port_u16().is_some_and(|port| port != 0))
                    && uri.query().is_none()
                    && uri.path() == "/"
                    && !text.contains('#'),
                "接入地址应为 {scheme}://主机名:端口，不含用户名、路径、查询或片段"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_both_schemes_only_with_the_explicitly_selected_transport() -> Result<()> {
        let listen = "127.0.0.1:4941".parse()?;
        for (this, other) in [
            (Transport::Https, Transport::Plaintext),
            (Transport::Plaintext, Transport::Https),
        ] {
            for host in ["node.internal:4941", "[::1]:4941", "192.0.2.4"] {
                let address = format!("{}://{host}", this.scheme());
                this.validate_network(listen, Some(&address))?;
                assert!(other.validate_network(listen, Some(&address)).is_err());
            }
            for suffix in [
                "u@node.internal",
                "node.internal:0",
                "node.internal:",
                "node.internal:65536",
                "node.internal/path",
                "node.internal?token=x",
                "node.internal#fragment",
            ] {
                let address = format!("{}://{suffix}", this.scheme());
                assert!(
                    this.validate_network(listen, Some(&address)).is_err(),
                    "{address}"
                );
            }
            this.validate_network(listen, None)?;
            assert!(
                this.validate_network("0.0.0.0:4941".parse()?, None)
                    .is_err()
            );
            let address = format!("{}://node.internal:4941", this.scheme());
            this.validate_network("[::]:4941".parse()?, Some(&address))?;
            assert!(this.validate_network("127.0.0.1:0".parse()?, None).is_err());
        }
        Ok(())
    }
}
