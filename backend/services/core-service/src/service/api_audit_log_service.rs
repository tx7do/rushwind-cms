//! The api-audit-log service (api_audit_log_service.go).

use sea_orm::EntityTrait as _;
use sea_orm::Set;
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto};
use store::paging::fetch_paged;

use proto::proto::audit::service::v1 as auditv1;

fn api_audit_proto(r: store::entities::sys_api_audit_logs::Model) -> auditv1::ApiAuditLog {
    auditv1::ApiAuditLog {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        user_id: r.user_id,
        username: r.username,
        source: r.source,
        ip_address: r.ip_address,
        referer: r.referer,
        app_version: r.app_version,
        http_method: r.http_method,
        path: r.path,
        request_uri: r.request_uri,
        api_module: r.api_module,
        api_operation: r.api_operation,
        api_description: r.api_description,
        request_id: r.request_id,
        trace_id: r.trace_id,
        latency_ms: r.latency_ms.map(|v| v as u32),
        success: r.success,
        status_code: r.status_code.map(|v| v as u32),
        reason: r.reason,
        created_at: r.created_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub async fn insert_api_audit(
    db: &sea_orm::DatabaseConnection,
    d: auditv1::ApiAuditLog,
) -> Result<(), Status> {
    use sea_orm::ActiveModelTrait;
    store::entities::sys_api_audit_logs::ActiveModel {
        tenant_id: Set(d.tenant_id),
        user_id: Set(d.user_id),
        username: Set(d.username),
        source: Set(d.source),
        ip_address: Set(d.ip_address),
        referer: Set(d.referer),
        app_version: Set(d.app_version),
        http_method: Set(d.http_method),
        path: Set(d.path),
        request_uri: Set(d.request_uri),
        api_module: Set(d.api_module),
        api_operation: Set(d.api_operation),
        api_description: Set(d.api_description),
        request_id: Set(d.request_id),
        trace_id: Set(d.trace_id),
        latency_ms: Set(d.latency_ms.map(|v| v as i64)),
        success: Set(d.success),
        status_code: Set(d.status_code.map(|v| v as i64)),
        reason: Set(d.reason),
        created_at: Set(Some(store::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(db_status)?;
    Ok(())
}

pub struct ApiAuditLogService {
    pub state: std::sync::Arc<crate::state::AppState>,
}

pub struct LoginAuditLogServiceImpl {
    pub state: std::sync::Arc<crate::state::AppState>,
}

pub struct OperationAuditLogServiceImpl {
    pub state: std::sync::Arc<crate::state::AppState>,
}

#[async_trait::async_trait]
impl auditv1::api_audit_log_service_server::ApiAuditLogService for ApiAuditLogService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<auditv1::ListApiAuditLogResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            store::entities::sys_api_audit_logs::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(auditv1::ListApiAuditLogResponse {
            items: rows.into_iter().map(api_audit_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<auditv1::GetApiAuditLogRequest>,
    ) -> Result<Response<auditv1::ApiAuditLog>, Status> {
        let req = request.into_inner();
        let Some(auditv1::get_api_audit_log_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = store::entities::sys_api_audit_logs::Entity::find_by_id(id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("audit log"))?;
        Ok(Response::new(api_audit_proto(row)))
    }

    async fn create(
        &self,
        request: Request<auditv1::CreateApiAuditLogRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        insert_api_audit(&self.state.db, data).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use auditv1::api_audit_log_service_server::ApiAuditLogService as _;
    use auditv1::get_api_audit_log_request::QueryBy;
    use auditv1::{ApiAuditLog, CreateApiAuditLogRequest, GetApiAuditLogRequest};
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn log_row(id: i64) -> store::entities::sys_api_audit_logs::Model {
        store::entities::sys_api_audit_logs::Model {
            id,
            created_at: None,
            tenant_id: Some(0),
            user_id: Some(7),
            username: Some("admin".into()),
            source: Some("admin".into()),
            ip_address: Some("127.0.0.1".into()),
            geo_location: None,
            device_info: None,
            referer: None,
            app_version: None,
            http_method: Some("GET".into()),
            path: Some("/api/tasks".into()),
            request_uri: None,
            api_module: Some("task".into()),
            api_operation: Some("core.task.list".into()),
            api_description: None,
            request_id: Some("req-1".into()),
            trace_id: None,
            span_id: None,
            latency_ms: Some(12),
            success: Some(true),
            status_code: Some(200),
            reason: None,
            request_header: None,
            request_body: None,
            response: None,
            log_hash: None,
            signature: None,
        }
    }

    #[tokio::test]
    async fn insert_api_audit_stamps_and_writes_the_row() {
        let state = Script::new().q([log_row(1)]).state();
        insert_api_audit(
            &state.db,
            ApiAuditLog {
                latency_ms: Some(33),
                status_code: Some(201),
                success: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_api_audit_logs\""),
            "{}",
            log[0]
        );
        // The write failing surfaces as Internal.
        let bare = state_bare();
        let err = insert_api_audit(&bare.db, ApiAuditLog::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([log_row(1)]).state();
        let svc = ApiAuditLogService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        let item = &resp.items[0];
        assert_eq!(item.id, Some(1));
        assert_eq!(item.latency_ms, Some(12));
        assert_eq!(item.status_code, Some(200));
        assert_eq!(item.api_operation.as_deref(), Some("core.task.list"));
        assert_eq!(item.source.as_deref(), Some("admin"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = ApiAuditLogService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_only_by_id() {
        let req = |q: Option<QueryBy>| {
            Request::new(GetApiAuditLogRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = ApiAuditLogService {
            state: Script::new().q([log_row(2)]).state(),
        };
        let got = svc
            .get(req(Some(QueryBy::Id(2))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));
        assert_eq!(got.username.as_deref(), Some("admin"));

        let svc = ApiAuditLogService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = ApiAuditLogService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(QueryBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_requires_the_data_and_writes() {
        let svc = ApiAuditLogService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateApiAuditLogRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([log_row(3)]).state();
        let svc = ApiAuditLogService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateApiAuditLogRequest {
            data: Some(ApiAuditLog {
                path: Some("/x".into()),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);
    }
}
