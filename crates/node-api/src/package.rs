use crate::{Backend, TransferBody, TransferGrant, file_transfer, proto};
use axum::{
    Router,
    extract::{Path, Request, State},
    response::{IntoResponse, Response},
    routing::any,
};
use http::{HeaderValue, Method, StatusCode, header};
use std::sync::Arc;
use tonic::Status;

pub(crate) const ROUTE_PREFIX: &str = "/gsm/package-upload";

#[tonic::async_trait]
pub trait PackageMaintenance: Send + Sync {
    fn endpoint(&self) -> &str;
    fn policy(&self) -> Result<proto::PackagePolicy, Status>;
    async fn begin_upload(
        &self,
        request: proto::BeginPackageUploadRequest,
    ) -> Result<TransferGrant, Status>;
    async fn get_upload(
        &self,
        request: proto::TransferQuery,
    ) -> Result<proto::PackageUpload, Status>;
    async fn prepare(
        &self,
        request: proto::PreparePackageRequest,
    ) -> Result<proto::TaskStatus, Status>;
    async fn apply(&self, request: proto::ApplyPackageRequest)
    -> Result<proto::TaskStatus, Status>;
    async fn upload(
        &self,
        id: String,
        ticket: String,
        length: Option<u64>,
        body: TransferBody,
    ) -> Result<(), Status>;
}

pub(crate) fn routes<B: Backend>(router: Router, backend: Arc<B>) -> Router {
    router.merge(
        Router::new()
            .route(
                &format!("{ROUTE_PREFIX}/{{id}}/{{ticket}}"),
                any(exchange::<B>),
            )
            .with_state(backend),
    )
}

async fn exchange<B: Backend>(
    State(backend): State<Arc<B>>,
    Path((id, ticket)): Path<(String, String)>,
    request: Request,
) -> Response {
    let mut response = dispatch(backend.as_ref(), id, ticket, request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn dispatch<B: Backend>(
    backend: &B,
    id: String,
    ticket: String,
    request: Request,
) -> Response {
    if !file_transfer::valid_key(&id)
        || !file_transfer::valid_key(&ticket)
        || request.uri().query().is_some()
    {
        return StatusCode::NOT_FOUND.into_response();
    }
    let Some(maintenance) = backend.package_maintenance() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    match *request.method() {
        Method::OPTIONS => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                HeaderValue::from_static("PUT"),
            );
            response.headers_mut().insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                HeaderValue::from_static("Content-Type"),
            );
            response
        }
        Method::PUT => {
            // HTTP 入口仅消耗本次上传票据，绝不用浏览器跨域凭据执行管理操作。
            let length = match file_transfer::body_length(request.headers()) {
                Ok(length) => length,
                Err(status) => return status.into_response(),
            };
            match maintenance
                .upload(id, ticket, length, request.into_body())
                .await
            {
                Ok(()) => StatusCode::NO_CONTENT.into_response(),
                Err(error) => file_transfer::error_response(error),
            }
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}
