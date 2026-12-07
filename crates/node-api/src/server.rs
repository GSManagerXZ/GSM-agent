use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use futures_util::StreamExt as _;
use http::{StatusCode, Version};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_stream::{Stream, wrappers::TcpListenerStream};
use tonic::{Request, Response, Status, service::Routes, transport::Server};

use crate::{
    FileTransfer, Identity, PackageMaintenance, file_transfer, package,
    proto::{
        self,
        file_transfer_service_server::{FileTransferService, FileTransferServiceServer},
        node_service_server::{NodeService, NodeServiceServer},
        package_service_server::{PackageService, PackageServiceServer},
        plugin_management_service_server::{
            PluginManagementService, PluginManagementServiceServer,
        },
        plugin_service_server::{PluginService, PluginServiceServer},
        resource_service_server::{ResourceService, ResourceServiceServer},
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

    fn resources(&self) -> Option<&dyn Resources> {
        None
    }

    fn package_maintenance(&self) -> Option<&dyn PackageMaintenance> {
        None
    }

    fn file_transfer(&self) -> Option<&dyn FileTransfer> {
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

pub type ResourceEvents =
    Pin<Box<dyn Stream<Item = Result<proto::ResourceReading, Status>> + Send>>;

#[tonic::async_trait]
pub trait Resources: Send + Sync {
    async fn watch(&self, request: proto::ResourceWatchRequest) -> Result<ResourceEvents, Status>;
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
    async fn get_plugin_config(
        &self,
        _: proto::GetPluginConfigRequest,
    ) -> Result<proto::GetPluginConfigReply, Status> {
        Err(Status::unimplemented("节点未提供插件配置读取"))
    }
    async fn save_plugin_config(
        &self,
        _: proto::SavePluginConfigRequest,
    ) -> Result<proto::SavePluginConfigReply, Status> {
        Err(Status::unimplemented("节点未提供插件配置保存"))
    }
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
    let mut tls = identity.server_config().map_err(|_| ServeError::Tls)?;
    let mixed = backend.file_transfer().is_some() || backend.package_maintenance().is_some();
    let routes = management_routes(backend, identity.token_hash(), mixed);
    drop(identity);
    let mut server = Server::builder().accept_http1(mixed);
    let server = server.add_routes(routes);
    let incoming = TcpListenerStream::new(listener);
    let result = if let Some(tls) = &mut tls {
        tls.alpn_protocols.push(b"h2".to_vec());
        if mixed {
            tls.alpn_protocols.push(b"http/1.1".to_vec());
        }
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(tls.clone()));
        // 别让一条未完成的握手阻塞同一监听器上的管理和传输连接。
        let secure = incoming
            .map(move |socket| {
                let acceptor = acceptor.clone();
                async move {
                    match socket {
                        Ok(socket) => match tokio::time::timeout(
                            Duration::from_secs(10),
                            acceptor.accept(socket),
                        )
                        .await
                        {
                            Ok(Ok(tls)) => Some(Ok(tls)),
                            _ => None,
                        },
                        Err(error) => Some(Err(error)),
                    }
                }
            })
            .buffer_unordered(64)
            .filter_map(std::future::ready);
        server.serve_with_incoming_shutdown(secure, shutdown).await
    } else {
        server
            .serve_with_incoming_shutdown(incoming, shutdown)
            .await
    };
    result.map_err(ServeError::Transport)
}

struct Rpc<B>(Arc<B>);

fn management_routes(backend: impl Backend, token_hash: [u8; 32], mixed: bool) -> Routes {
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
    let routes = if backend.terminal().is_some() {
        routes.add_service(TerminalServiceServer::with_interceptor(
            Rpc(Arc::clone(&backend)),
            authenticate,
        ))
    } else {
        routes
    };
    let routes = if backend.resources().is_some() {
        routes.add_service(ResourceServiceServer::with_interceptor(
            Rpc(Arc::clone(&backend)),
            authenticate,
        ))
    } else {
        routes
    };
    if !mixed {
        return routes;
    }
    let files = backend.file_transfer().is_some();
    let packages = backend.package_maintenance().is_some();
    let routes = if files {
        routes.add_service(FileTransferServiceServer::with_interceptor(
            Rpc(Arc::clone(&backend)),
            authenticate,
        ))
    } else {
        routes
    };
    let routes = if packages {
        routes.add_service(PackageServiceServer::with_interceptor(
            Rpc(Arc::clone(&backend)),
            authenticate,
        ))
    } else {
        routes
    };
    let mut router = routes
        .into_axum_router()
        .route_layer(axum::middleware::from_fn(require_h2));
    if files {
        router = file_transfer::routes(router, Arc::clone(&backend));
    }
    if packages {
        router = package::routes(router, backend);
    }
    router.into()
}

async fn require_h2(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if request.version() != Version::HTTP_2 {
        return StatusCode::HTTP_VERSION_NOT_SUPPORTED.into_response();
    }
    next.run(request).await
}

#[tonic::async_trait]
impl<B: Backend> FileTransferService for Rpc<B> {
    async fn create_transfer(
        &self,
        request: Request<proto::CreateTransferRequest>,
    ) -> Result<Response<proto::TransferAccess>, Status> {
        let provider = self
            .0
            .file_transfer()
            .ok_or_else(|| Status::unimplemented("节点未提供文件直传"))?;
        let grant = provider.create(request.into_inner()).await?;
        file_transfer::grant_reply(provider.endpoint(), grant).map(Response::new)
    }

    async fn get_transfer_status(
        &self,
        request: Request<proto::TransferQuery>,
    ) -> Result<Response<proto::TransferStatus>, Status> {
        self.0
            .file_transfer()
            .ok_or_else(|| Status::unimplemented("节点未提供文件直传"))?
            .status(request.into_inner())
            .await
            .map(Response::new)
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

#[tonic::async_trait]
impl<B: Backend> ResourceService for Rpc<B> {
    type WatchStream = ResourceEvents;

    async fn watch(
        &self,
        request: Request<proto::ResourceWatchRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        self.0
            .resources()
            .ok_or_else(|| Status::unimplemented("节点未提供资源订阅"))?
            .watch(request.into_inner())
            .await
            .map(Response::new)
    }
}

#[tonic::async_trait]
impl<B: Backend> PackageService for Rpc<B> {
    async fn get_policy(&self, _: Request<()>) -> Result<Response<proto::PackagePolicy>, Status> {
        Ok(Response::new(self.packages()?.policy()))
    }

    async fn begin_upload(
        &self,
        request: Request<proto::BeginPackageUploadRequest>,
    ) -> Result<Response<proto::TransferAccess>, Status> {
        let provider = self.packages()?;
        let grant = provider.begin_upload(request.into_inner()).await?;
        file_transfer::grant_reply_at(provider.endpoint(), package::ROUTE_PREFIX, grant)
            .map(Response::new)
    }

    async fn get_upload(
        &self,
        request: Request<proto::TransferQuery>,
    ) -> Result<Response<proto::PackageUpload>, Status> {
        self.packages()?
            .get_upload(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn prepare(
        &self,
        request: Request<proto::PreparePackageRequest>,
    ) -> Result<Response<proto::TaskStatus>, Status> {
        self.packages()?
            .prepare(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn apply(
        &self,
        request: Request<proto::ApplyPackageRequest>,
    ) -> Result<Response<proto::TaskStatus>, Status> {
        self.packages()?
            .apply(request.into_inner())
            .await
            .map(Response::new)
    }
}

impl<B: Backend> Rpc<B> {
    fn packages(&self) -> Result<&dyn PackageMaintenance, Status> {
        self.0
            .package_maintenance()
            .ok_or_else(|| Status::unimplemented("节点未提供包维护"))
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

    async fn get_plugin_config(
        &self,
        request: Request<proto::GetPluginConfigRequest>,
    ) -> Result<Response<proto::GetPluginConfigReply>, Status> {
        self.management()?
            .get_plugin_config(request.into_inner())
            .await
            .map(Response::new)
    }

    async fn save_plugin_config(
        &self,
        request: Request<proto::SavePluginConfigRequest>,
    ) -> Result<Response<proto::SavePluginConfigReply>, Status> {
        self.management()?
            .save_plugin_config(request.into_inner())
            .await
            .map(Response::new)
    }
}
