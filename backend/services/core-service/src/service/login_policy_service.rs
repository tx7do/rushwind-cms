//! The login-policy face — per-tenant authentication policy CRUD
//! (type/method as the varchar enum names the reference stores).
use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::sys_login_policies;
use store::paging::fetch_paged;

use proto::proto::authentication::service::v1 as authv1;

/// The proto enum ordinal → the varchar value name the golden schema
/// stores (the EnumTypeConverter name-map behavior; unknown ordinals
/// stay unset).
macro_rules! enum_name {
    ($ty:ty) => {
        |v: i32| -> Option<String> {
            <$ty as TryFrom<i32>>::try_from(v)
                .ok()
                .map(|e| e.as_str_name().to_string())
        }
    };
}

// ── LoginPolicy ──────────────────────────────────────────────────────

fn login_policy_proto(r: sys_login_policies::Model) -> authv1::LoginPolicy {
    authv1::LoginPolicy {
        id: Some(r.id),
        target_id: r.target_id,
        method: r.method.map(|_| 1),
        value: r.value,
        reason: r.reason,
        tenant_id: r.tenant_id,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct LoginPolicyService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl authv1::login_policy_service_server::LoginPolicyService for LoginPolicyService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<authv1::ListLoginPolicyResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_login_policies::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(authv1::ListLoginPolicyResponse {
            items: rows.into_iter().map(login_policy_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<authv1::GetLoginPolicyRequest>,
    ) -> Result<Response<authv1::LoginPolicy>, Status> {
        let req = request.into_inner();
        let Some(authv1::get_login_policy_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = login_policy_repo::login_policies_by_id(&self.state.db, id).await?;
        Ok(Response::new(login_policy_proto(row)))
    }

    async fn create(
        &self,
        request: Request<authv1::CreateLoginPolicyRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let mut a = sys_login_policies::ActiveModel {
            tenant_id: Set(data.tenant_id),
            target_id: Set(data.target_id),
            value: Set(data.value),
            reason: Set(data.reason),
            created_by: Set(data.created_by),
            created_at: Set(Some(store::now())),
            ..Default::default()
        };
        if let Some(name) = data.r#type.and_then(enum_name!(authv1::login_policy::Type)) {
            a.r#type = Set(Some(name));
        }
        if let Some(name) = data
            .method
            .and_then(enum_name!(authv1::login_policy::Method))
        {
            a.method = Set(Some(name));
        }
        a.insert(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<authv1::UpdateLoginPolicyRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // 不存在则创建
        if req.allow_missing.unwrap_or(false)
            && login_policy_repo::login_policies_by_id(&self.state.db, req.id)
                .await
                .is_err()
        {
            let mut create_data = data;
            create_data.created_by = create_data.updated_by;
            create_data.updated_by = None;
            Self {
                state: Arc::clone(&self.state),
            }
            .create(Request::new(authv1::CreateLoginPolicyRequest {
                data: Some(create_data),
            }))
            .await?;
            return Ok(Response::new(pbjson_types::Empty {}));
        }
        let mut a = <sys_login_policies::ActiveModel as std::default::Default>::default();
        if let Some(v) = data.target_id {
            a.target_id = Set(Some(v));
        }
        if let Some(name) = data.r#type.and_then(enum_name!(authv1::login_policy::Type)) {
            a.r#type = Set(Some(name));
        }
        if let Some(name) = data
            .method
            .and_then(enum_name!(authv1::login_policy::Method))
        {
            a.method = Set(Some(name));
        }
        if let Some(v) = data.value {
            a.value = Set(Some(v));
        }
        if let Some(v) = data.reason {
            a.reason = Set(Some(v));
        }
        a.updated_at = Set(Some(store::now()));
        sys_login_policies::Entity::update_many()
            .set(a)
            .filter(sys_login_policies::Column::Id.eq(req.id))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<authv1::DeleteLoginPolicyRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(authv1::delete_login_policy_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        login_policy_repo::delete_login_policies(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::login_policy_repo;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::authentication::service::v1::delete_login_policy_request::QueryBy;
    use proto::proto::authentication::service::v1::get_login_policy_request::QueryBy as GetBy;
    use proto::proto::authentication::service::v1::login_policy_service_server::LoginPolicyService as _;
    use proto::proto::authentication::service::v1::{
        CreateLoginPolicyRequest, DeleteLoginPolicyRequest, GetLoginPolicyRequest, LoginPolicy,
        UpdateLoginPolicyRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn lp_row(id: i64) -> sys_login_policies::Model {
        sys_login_policies::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(0),
            target_id: Some(7),
            value: Some("1.2.3.4".into()),
            reason: Some("blocked".into()),
            r#type: Some("BLACKLIST".into()),
            method: Some("IP".into()),
        }
    }

    fn lp_data() -> Option<LoginPolicy> {
        Some(LoginPolicy {
            target_id: Some(7),
            r#type: Some(authv1::login_policy::Type::Blacklist as i32),
            method: Some(authv1::login_policy::Method::Ip as i32),
            value: Some("10.0.0.1".into()),
            reason: Some("why".into()),
            tenant_id: Some(0),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([lp_row(1)]).state();
        let svc = LoginPolicyService {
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
        // The stored varchar method reads back its fixed ordinal face.
        assert_eq!(item.method, Some(1));
        assert_eq!(item.value.as_deref(), Some("1.2.3.4"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = LoginPolicyService {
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
        let req = |q: Option<GetBy>| {
            Request::new(GetLoginPolicyRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = LoginPolicyService {
            state: Script::new().q([lp_row(2)]).state(),
        };
        let got = svc.get(req(Some(GetBy::Id(2)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(2));
        assert_eq!(got.reason.as_deref(), Some("blocked"));

        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = LoginPolicyService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_inserts_and_requires_the_data() {
        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateLoginPolicyRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([lp_row(4)]).state();
        let svc = LoginPolicyService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateLoginPolicyRequest { data: lp_data() }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_login_policies\""),
            "{}",
            log[0]
        );
        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateLoginPolicyRequest { data: lp_data() }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_follows_the_allow_missing_switch() {
        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc
            .update(Request::new(UpdateLoginPolicyRequest {
                id: 1,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let update = |allow_missing: bool| {
            Request::new(UpdateLoginPolicyRequest {
                id: 3,
                allow_missing: Some(allow_missing),
                data: lp_data(),
                ..Default::default()
            })
        };
        // Missing without the switch: the bulk update still runs (and
        // affects nothing).
        let state = Script::new().exec(0).state();
        let svc = LoginPolicyService {
            state: Arc::clone(&state),
        };
        svc.update(update(false)).await.unwrap();
        assert!(sql_log(&state.db)[0].starts_with("UPDATE \"sys_login_policies\""));

        // Missing with the switch: the create fallback (the by-id lookup
        // misses, then the insert answers through RETURNING).
        let state = Script::new().none().q([lp_row(3)]).state();
        let svc = LoginPolicyService {
            state: Arc::clone(&state),
        };
        svc.update(update(true)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("INSERT INTO \"sys_login_policies\""),
            "{}",
            log[1]
        );

        // Present with the switch: the plain bulk update.
        let state = Script::new().q([lp_row(3)]).exec(1).state();
        let svc = LoginPolicyService {
            state: Arc::clone(&state),
        };
        svc.update(update(true)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"sys_login_policies\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"value\""), "{}", log[1]);

        // The bulk update failing surfaces as Internal.
        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc.update(update(false)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteLoginPolicyRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = LoginPolicyService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteLoginPolicyRequest {
            query_by: Some(QueryBy::Id(2)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_login_policies\""));
        let svc = LoginPolicyService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteLoginPolicyRequest {
                query_by: Some(QueryBy::Id(2)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
