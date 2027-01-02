//! The PolicyEvaluationLogService — the permission engine's decision
//! audit face (the reference's policy_evaluation_log_service.go): the
//! paged listing, the by-id fetch and the append.

use std::sync::Arc;

use tonic::{Request, Response, Status};

use permissionv1::policy_evaluation_log_service_server::PolicyEvaluationLogService;
use proto::proto::permission::service::v1 as permv1;
use proto::proto::permission::service::v1 as permissionv1;

use crate::data::policy_evaluation_log_repo as repo;
use crate::state::{bad, ts_to_proto, AppState};

pub struct PolicyEvaluationLogServiceImpl {
    pub state: Arc<AppState>,
}

/// The entity row → the proto message.
fn policy_evaluation_log_proto(
    r: store::entities::sys_policy_evaluation_logs::Model,
) -> permv1::PolicyEvaluationLog {
    permv1::PolicyEvaluationLog {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        user_id: Some(r.user_id),
        membership_id: Some(r.membership_id),
        permission_id: Some(r.permission_id),
        policy_id: r.policy_id,
        request_path: r.request_path,
        request_method: r.request_method,
        result: Some(r.result),
        effect_details: r.effect_details,
        scope_sql: r.scope_sql,
        ip_address: r.ip_address,
        trace_id: r.trace_id,
        evaluation_context: r.evaluation_context,
        log_hash: r.log_hash,
        signature: r.signature,
        created_at: r.created_at.and_then(ts_to_proto),
    }
}

#[async_trait::async_trait]
impl PolicyEvaluationLogService for PolicyEvaluationLogServiceImpl {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permv1::ListPolicyEvaluationLogResponse>, Status> {
        let (rows, total) = repo::list(&self.state.db, &request.into_inner()).await?;
        Ok(Response::new(permv1::ListPolicyEvaluationLogResponse {
            items: rows.into_iter().map(policy_evaluation_log_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<permv1::GetPolicyEvaluationLogRequest>,
    ) -> Result<Response<permv1::PolicyEvaluationLog>, Status> {
        let req = request.into_inner();
        let Some(permv1::get_policy_evaluation_log_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = repo::by_id(&self.state.db, id).await?;
        Ok(Response::new(policy_evaluation_log_proto(row)))
    }

    async fn create(
        &self,
        request: Request<permv1::CreatePolicyEvaluationLogRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let Some(data) = request.into_inner().data else {
            return Err(bad("invalid parameter"));
        };
        repo::insert(&self.state.db, data).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use permv1::get_policy_evaluation_log_request::QueryBy;
    use permv1::{CreatePolicyEvaluationLogRequest, GetPolicyEvaluationLogRequest};
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn log_row(id: i64) -> store::entities::sys_policy_evaluation_logs::Model {
        store::entities::sys_policy_evaluation_logs::Model {
            id,
            created_at: None,
            tenant_id: Some(1),
            user_id: 7,
            membership_id: 8,
            permission_id: 9,
            policy_id: Some(4),
            request_path: Some("/api/tasks".into()),
            request_method: Some("GET".into()),
            result: true,
            effect_details: None,
            scope_sql: None,
            ip_address: Some("127.0.0.1".into()),
            trace_id: None,
            evaluation_context: None,
            log_hash: None,
            signature: None,
        }
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([log_row(1)]).state();
        let svc = PolicyEvaluationLogServiceImpl {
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
        assert_eq!(item.user_id, Some(7));
        assert_eq!(item.permission_id, Some(9));
        assert_eq!(item.result, Some(true));
        assert_eq!(item.request_path.as_deref(), Some("/api/tasks"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = PolicyEvaluationLogServiceImpl {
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
            Request::new(GetPolicyEvaluationLogRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = PolicyEvaluationLogServiceImpl {
            state: Script::new().q([log_row(2)]).state(),
        };
        let got = svc
            .get(req(Some(QueryBy::Id(2))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));
        assert_eq!(got.membership_id, Some(8));

        let svc = PolicyEvaluationLogServiceImpl {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = PolicyEvaluationLogServiceImpl {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(QueryBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_appends_and_requires_the_data() {
        let svc = PolicyEvaluationLogServiceImpl {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePolicyEvaluationLogRequest {
                data: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");

        let state = Script::new().q([log_row(3)]).state();
        let svc = PolicyEvaluationLogServiceImpl {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreatePolicyEvaluationLogRequest {
            data: Some(permv1::PolicyEvaluationLog {
                user_id: Some(7),
                permission_id: Some(9),
                result: Some(false),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_policy_evaluation_logs\""),
            "{}",
            log[0]
        );
        // A failing append surfaces as Internal.
        let svc = PolicyEvaluationLogServiceImpl {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePolicyEvaluationLogRequest {
                data: Some(permv1::PolicyEvaluationLog::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
