use std::{future::Future, pin::Pin, sync::Arc};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_stream::{Stream, wrappers::TcpListenerStream};
use tonic::{
    Request, Response, Status,
    service::Routes,
    transport::{Server, ServerTlsConfig},
};

use crate::{
    Identity,
    proto::{
        self,
        node_service_server::{NodeService, NodeServiceServer},
        plugin_management_service_server::{
            PluginManagementService, PluginManagementServiceServer,
        },
        plugin_service_server::{PluginService, PluginServiceServer},
        task_service_server::{TaskService, TaskServiceServer},
        terminal_service_server::{TerminalService, TerminalServiceServer},
    },
};

#[tonic::async_trait]
pub trait Backend: Send + Sync + 'static {
    fn node_info(&self) -> Result<proto::NodeInfo, Status>;
    async fn capabilities(&self) -> Result<proto::CapabilityList, Status>;
    async fn invoke(&self, request: proto::InvokeRequest) -> Result<proto::InvokeReply, Status>;

    fn plugin_management(&self) -> Option<&dyn PluginManagement> {
        None
    }

    fn task_management(&self) -> Option<&dyn TaskManagement> {
        None
    }

    fn terminal(&self) -> Option<&dyn Terminal> {
        None
    }
}

pub type TerminalEvents = Pin<Box<dyn Stream<Item = Result<proto::TerminalEvent, Status>> + Send>>;

#[tonic::async_trait]
pub trait Terminal: Send + Sync {
    async fn attach(
        &self,
        requests: tonic::Streaming<proto::TerminalRequest>,
    ) -> Result<TerminalEvents, Status>;
}

#[tonic::async_trait]
pub trait TaskManagement: Send + Sync {
    async fn get_task(&self, request: proto::GetTaskRequest) -> Result<proto::TaskStatus, Status>;
    async fn cancel_task(
        &self,
        request: proto::CancelTaskRequest,
    ) -> Result<proto::TaskStatus, Status>;
}

#[tonic::async_trait]
pub trait PluginManagement: Send + Sync {
    async fn list_plugins(&self) -> Result<proto::PluginInventory, Status>;
    async fn install_plugin(
        &self,
        request: proto::InstallPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status>;
    async fn set_plugin_enabled(
        &self,
        request: proto::SetPluginEnabledRequest,
    ) -> Result<proto::PluginMutationReply, Status>;
    async fn force_stop_plugin(
        &self,
        request: proto::ForceStopPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status>;
    async fn uninstall_plugin(
        &self,
        request: proto::UninstallPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status>;
    async fn reload_plugin(
        &self,
        request: proto::ReloadPluginRequest,
    ) -> Result<proto::PluginMutationReply, Status>;
}

#[derive(Debug, Error)]
pub enum ServeError {
    #[error("无法配置节点服务端 TLS")]
    Tls,
    #[error("节点 gRPC 监听退出：{0}")]
    Transport(#[source] tonic::transport::Error),
}

pub async fn serve(
    listener: TcpListener,
    identity: Identity,
    backend: impl Backend,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    let server = Server::builder();
    let mut server = match identity.tonic_identity() {
        Some(tls) => server
            .tls_config(ServerTlsConfig::new().identity(tls))
            .map_err(|_| ServeError::Tls)?,
        None => server,
    };
    let grpc = management_routes(backend, identity.token_hash());
    drop(identity);
    server
        .add_routes(grpc)
        .serve_with_incoming_shutdown(TcpListenerStream::new(listener), shutdown)
        .await
        .map_err(ServeError::Transport)
}

struct Rpc<B>(Arc<B>);

// 文件插件可在同一 TLS 监听器装配；插件管理本身不注册文件传输入口。
fn management_routes(backend: impl Backend, token_hash: [u8; 32]) -> Routes {
    let backend = Arc::new(backend);
    let authenticate = move |request: Request<()>| authenticate(request, &token_hash);
    let routes = Routes::new(NodeServiceServer::with_interceptor(
        Rpc(Arc::clone(&backend)),
        authenticate,
    ))
    .add_service(PluginServiceServer::with_interceptor(
        Rpc(Arc::clone(&backend)),
        authenticate,
    ));
    let routes = if backend.plugin_management().is_some() {
        routes.add_service(PluginManagementServiceServer::with_interceptor(
            Rpc(Arc::clone(&backend)),
            authenticate,
        ))
    } else {
        routes
    };
    let routes = if backend.task_management().is_some() {
        routes.add_service(TaskServiceServer::with_interceptor(
            Rpc(Arc::clone(&backend)),
            authenticate,
        ))
    } else {
        routes
    };
    if backend.terminal().is_some() {
        routes.add_service(TerminalServiceServer::with_interceptor(
            Rpc(backend),
            authenticate,
        ))
    } else {
        routes
    }
}

#[tonic::async_trait]
impl<B: Backend> TerminalService for Rpc<B> {
    type AttachStream = TerminalEvents;

    async fn attach(
        &self,
        request: Request<tonic::Streaming<proto::TerminalRequest>>,
    ) -> Result<Response<Self::AttachStream>, Status> {
        self.0
            .terminal()
            .ok_or_else(|| Status::unimplemented("节点未提供终端流"))?
            .attach(request.into_inner())
            .await
            .map(Response::new)
    }
}

fn authenticate(request: Request<()>, token_hash: &[u8; 32]) -> Result<Request<()>, Status> {
    let all = request.metadata().get_all("authorization");
    let mut values = all.iter();
    let token = values
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token);
    if let Some(token) = token {
        let digest: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        if values.next().is_none() && bool::from(digest.ct_eq(token_hash)) {
            return Ok(request);
        }
    }
    Err(Status::unauthenticated("缺少有效的节点令牌"))
}

#[tonic::async_trait]
impl<B: Backend> NodeService for Rpc<B> {
    async fn get_node_info(&self, _: Request<()>) -> Result<Response<proto::NodeInfo>, Status> {
        self.0.node_info().map(Response::new)
    }

    async fn list_capabilities(
        &self,
        _: Request<()>,
    ) -> Result<Response<proto::CapabilityList>, Status> {
        self.0.capabilities().await.map(Response::new)
    }
}

#[tonic::async_trait]
impl<B: Backend> PluginService for Rpc<B> {
    async fn invoke(
        &self,
        request: Request<proto::InvokeRequest>,
    ) -> Result<Response<proto::InvokeReply>, Status> {
        self.0.invoke(request.into_inner()).await.map(Response::new)
    }
}

#[tonic::async_trait]
impl<B: Backend> TaskService for Rpc<B> {
    async fn get_task(
        &self,
        request: Request<proto::GetTaskRequest>,
    ) -> Result<Response<proto::TaskStatus>, Status> {
        self.tasks()?
            .get_task(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn cancel_task(
        &self,
        request: Request<proto::CancelTaskRequest>,
    ) -> Result<Response<proto::TaskStatus>, Status> {
        self.tasks()?
            .cancel_task(request.into_inner())
            .await
            .map(Response::new)
    }
}

impl<B: Backend> Rpc<B> {
    fn tasks(&self) -> Result<&dyn TaskManagement, Status> {
        self.0
            .task_management()
            .ok_or_else(|| Status::unimplemented("节点未提供任务管理"))
    }

    fn management(&self) -> Result<&dyn PluginManagement, Status> {
        self.0
            .plugin_management()
            .ok_or_else(|| Status::unimplemented("节点未提供插件管理"))
    }
}

#[tonic::async_trait]
impl<B: Backend> PluginManagementService for Rpc<B> {
    async fn list_plugins(
        &self,
        _: Request<()>,
    ) -> Result<Response<proto::PluginInventory>, Status> {
        self.management()?.list_plugins().await.map(Response::new)
    }

    async fn install_plugin(
        &self,
        request: Request<proto::InstallPluginRequest>,
    ) -> Result<Response<proto::PluginMutationReply>, Status> {
        self.management()?
            .install_plugin(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn set_plugin_enabled(
        &self,
        request: Request<proto::SetPluginEnabledRequest>,
    ) -> Result<Response<proto::PluginMutationReply>, Status> {
        self.management()?
            .set_plugin_enabled(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn force_stop_plugin(
        &self,
        request: Request<proto::ForceStopPluginRequest>,
    ) -> Result<Response<proto::PluginMutationReply>, Status> {
        self.management()?
            .force_stop_plugin(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn uninstall_plugin(
        &self,
        request: Request<proto::UninstallPluginRequest>,
    ) -> Result<Response<proto::PluginMutationReply>, Status> {
        self.management()?
            .uninstall_plugin(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn reload_plugin(
        &self,
        request: Request<proto::ReloadPluginRequest>,
    ) -> Result<Response<proto::PluginMutationReply>, Status> {
        self.management()?
            .reload_plugin(request.into_inner())
            .await
            .map(Response::new)
    }
}
