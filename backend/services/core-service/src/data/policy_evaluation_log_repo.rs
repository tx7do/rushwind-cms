//! policyEvaluationLogRepo — the data layer of the policy-evaluation
//! log domain, mirroring the reference's `policy_evaluation_log_repo.go`:
//! the paged listing, the by-id fetch and the append-only insert (the
//! audit write face of the permission engine).

use sea_orm::{ActiveModelTrait, DatabaseConnection, EntityTrait, Set};
use tonic::Status;

use proto::proto::pagination::PagingRequest;
use proto::proto::permission::service::v1 as permv1;
use store::entities::sys_policy_evaluation_logs as entity;
use store::paging::fetch_paged;

use crate::state::{db_status, StatusResult};

/// The paged listing (the reference's List).
pub async fn list(
    db: &DatabaseConnection,
    req: &PagingRequest,
) -> StatusResult<(Vec<entity::Model>, u64)> {
    fetch_paged(db, entity::Entity::find(), req)
        .await
        .map_err(|e| Status::internal(e.message))
}

/// The by-id fetch (the reference's Get with the Id query).
pub async fn by_id(db: &DatabaseConnection, id: i64) -> StatusResult<entity::Model> {
    entity::Entity::find_by_id(id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| crate::state::not_found_status("policy evaluation log"))
}

/// The append (the reference's Create) — the log row lands verbatim,
/// created_at stamped now.
pub async fn insert(
    db: &DatabaseConnection,
    data: permv1::PolicyEvaluationLog,
) -> StatusResult<()> {
    entity::ActiveModel {
        tenant_id: Set(data.tenant_id),
        user_id: Set(data.user_id.unwrap_or(0)),
        membership_id: Set(data.membership_id.unwrap_or(0)),
        permission_id: Set(data.permission_id.unwrap_or(0)),
        policy_id: Set(data.policy_id),
        request_path: Set(data.request_path),
        request_method: Set(data.request_method),
        result: Set(data.result.unwrap_or(false)),
        effect_details: Set(data.effect_details),
        scope_sql: Set(data.scope_sql),
        ip_address: Set(data.ip_address),
        trace_id: Set(data.trace_id),
        evaluation_context: Set(data.evaluation_context),
        log_hash: Set(data.log_hash),
        signature: Set(data.signature),
        created_at: Set(Some(store::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(db_status)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, sql_log, state_bare, Script};

    fn log_row(id: i64) -> entity::Model {
        entity::Model {
            id,
            created_at: None,
            tenant_id: Some(1),
            user_id: 7,
            membership_id: 8,
            permission_id: 9,
            policy_id: None,
            request_path: Some("/x".into()),
            request_method: Some("GET".into()),
            result: true,
            effect_details: None,
            scope_sql: None,
            ip_address: None,
            trace_id: None,
            evaluation_context: None,
            log_hash: None,
            signature: None,
        }
    }

    #[tokio::test]
    async fn list_pages_count_then_select() {
        let state = Script::new().q([count_row(1)]).q([log_row(1)]).state();
        let (rows, total) = list(&state.db, &PagingRequest::default()).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, 1);
        let err = list(&state_bare().db, &PagingRequest::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn by_id_hits_misses_and_fails() {
        let state = Script::new().q([log_row(2)]).state();
        let got = by_id(&state.db, 2).await.unwrap();
        assert_eq!(got.id, 2);

        let state = Script::new().none().state();
        let err = by_id(&state.db, 9).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "policy evaluation log not found")
        );
        let err = by_id(&state_bare().db, 2).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn insert_appends_the_row_verbatim() {
        let state = Script::new().q([log_row(3)]).state();
        insert(
            &state.db,
            permv1::PolicyEvaluationLog {
                user_id: Some(7),
                result: Some(false),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_policy_evaluation_logs\""),
            "{}",
            log[0]
        );
        let err = insert(&state_bare().db, permv1::PolicyEvaluationLog::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
