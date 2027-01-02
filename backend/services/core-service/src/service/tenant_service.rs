//! The tenant service — the complete tenant face: list/get/resolve plus
//! create/update/delete and the tenant-with-admin bootstrap, mirroring
//! the reference's tenant_service.go.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use tonic::{Request, Response, Status};

use crate::data::tenant_repo;
use crate::service::context::optional_operator_user_id;
use crate::service::user_service::insert_credential;
use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::{
    sys_role_metadata, sys_role_permissions, sys_roles, sys_tenants, sys_user_roles, sys_users,
};
use store::paging::fetch_paged;

use proto::proto::identity::service::v1 as identityv1;

const TENANT_ADMIN_TEMPLATE_ROLE_CODE: &str = "template:tenant:manager";
const TENANT_ADMIN_ROLE_CODE: &str = "tenant:manager";
const TENANT_ADMIN_ROLE_NAME: &str = "租户管理员";

pub(crate) fn tenant_proto(r: sys_tenants::Model) -> identityv1::Tenant {
    identityv1::Tenant {
        id: Some(r.id),
        name: r.name,
        code: r.code,
        logo_url: r.logo_url,
        domain: r.domain,
        industry: r.industry,
        admin_user_id: r.admin_user_id,
        status: Some(1),
        r#type: Some(1),
        audit_status: r.audit_status.as_deref().map(|_| 1),
        subscription_plan: r.subscription_plan,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

// ── Tenant writes ────────────────────────────────────────────────────

/// 管理员名回填（参照 enrichRelations 的 AdminUserName 面，username
/// 形态；best-effort）。
async fn bind_admin_user_names(state: &AppState, items: &mut [identityv1::Tenant]) {
    let ids: std::collections::BTreeSet<i64> =
        items.iter().filter_map(|t| t.admin_user_id).collect();
    if ids.is_empty() {
        return;
    }
    let users: std::collections::HashMap<i64, String> = sys_users::Entity::find()
        .filter(sys_users::Column::Id.is_in(ids))
        .all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|u| u.username.map(|n| (u.id, n)))
        .collect();
    for t in items {
        if let Some(uid) = t.admin_user_id {
            t.admin_user_name = users.get(&uid).cloned();
        }
    }
}

pub struct TenantService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl identityv1::tenant_service_server::TenantService for TenantService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::ListTenantResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_tenants::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items: Vec<identityv1::Tenant> = rows.into_iter().map(tenant_proto).collect();
        bind_admin_user_names(&self.state, &mut items).await;
        Ok(Response::new(identityv1::ListTenantResponse {
            items,
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::CountTenantResponse>, Status> {
        use sea_orm::PaginatorTrait as _;
        let total = sys_tenants::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(identityv1::CountTenantResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<identityv1::GetTenantRequest>,
    ) -> Result<Response<identityv1::Tenant>, Status> {
        let req = request.into_inner();
        use identityv1::get_tenant_request::QueryBy;
        let row = match req.query_by {
            Some(QueryBy::Id(id)) => {
                sys_tenants::Entity::find_by_id(id)
                    .one(&self.state.db)
                    .await
            }
            Some(QueryBy::Code(code)) => {
                sys_tenants::Entity::find()
                    .filter(sys_tenants::Column::Code.eq(code))
                    .one(&self.state.db)
                    .await
            }
            Some(QueryBy::Name(name)) => {
                sys_tenants::Entity::find()
                    .filter(sys_tenants::Column::Name.eq(name))
                    .one(&self.state.db)
                    .await
            }
            None => return Err(bad("query_by required")),
        }
        .map_err(db_status)?
        .ok_or_else(|| not_found("tenant"))?;
        let mut tenant = tenant_proto(row);
        bind_admin_user_names(&self.state, std::slice::from_mut(&mut tenant)).await;
        Ok(Response::new(tenant))
    }

    async fn create(
        &self,
        request: Request<identityv1::CreateTenantRequest>,
    ) -> Result<Response<identityv1::Tenant>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = sys_tenants::ActiveModel {
            name: Set(Some(data.name.clone().unwrap_or_default())),
            code: Set(Some(data.code.clone().unwrap_or_default())),
            domain: Set(data.domain),
            industry: Set(data.industry),
            status: Set(Some("ON".to_string())),
            created_at: Set(Some(store::now())),
            updated_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        Ok(Response::new(tenant_proto(row)))
    }

    async fn update(
        &self,
        request: Request<identityv1::UpdateTenantRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_tenants::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("tenant"))?;
        let mut a: sys_tenants::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.name {
                a.name = Set(Some(v));
            }
            if let Some(v) = data.domain {
                a.domain = Set(Some(v));
            }
            if let Some(v) = data.status {
                a.status = Set(Some(if v == 1 { "ON" } else { "OFF" }.to_string()));
            }
        }
        a.updated_at = Set(Some(store::now()));
        a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<identityv1::DeleteTenantRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(identityv1::delete_tenant_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        tenant_repo::delete_tenants(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn tenant_exists(
        &self,
        request: Request<identityv1::TenantExistsRequest>,
    ) -> Result<Response<identityv1::TenantExistsResponse>, Status> {
        let req = request.into_inner();
        let row = sys_tenants::Entity::find()
            .filter(
                sea_orm::Condition::any()
                    .add(sys_tenants::Column::Code.eq(req.code.clone()))
                    .add(sys_tenants::Column::Name.eq(req.name.clone())),
            )
            .one(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(identityv1::TenantExistsResponse {
            exist: row.is_some(),
        }))
    }

    /// CreateTenantWithAdminUser — one transaction: create the tenant,
    /// copy the tenant-admin role template into it, create the admin
    /// user with that role, write the bcrypt credential, and point the
    /// tenant's admin_user_id at the new user. Any failure rolls the
    /// whole chain back.
    async fn create_tenant_with_admin_user(
        &self,
        request: Request<identityv1::CreateTenantWithAdminUserRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // 操作人身份必须从元数据推导，忽略客户端传入的 operator_user_id，
        // 防止伪造审计归属（缺失时按 0 记，与参照一致）
        let operator_id = optional_operator_user_id(&request);
        let req = request.into_inner();
        let Some(tenant) = req.tenant else {
            return Err(bad("invalid parameter"));
        };
        let Some(user) = req.user else {
            return Err(bad("invalid parameter"));
        };

        // The reference's duplicate check discards the flag (dead guard):
        // it only surfaces DB failures — the code unique index remains the
        // real conflict guard. Kept query-for-query.
        let _ = sys_tenants::Entity::find()
            .filter(
                sea_orm::Condition::all()
                    .add(sys_tenants::Column::Code.eq(tenant.code.clone().unwrap_or_default()))
                    .add(sys_tenants::Column::Name.eq(tenant.name.clone().unwrap_or_default())),
            )
            .one(&self.state.db)
            .await
            .map_err(db_status)?;

        let txn = self.state.db.begin().await.map_err(db_status)?;
        let now = store::now();

        // 1. The tenant row.
        let tenant_row = sys_tenants::ActiveModel {
            name: Set(tenant.name.clone()),
            code: Set(tenant.code.clone()),
            domain: Set(tenant.domain.clone()),
            logo_url: Set(tenant.logo_url.clone()),
            industry: Set(tenant.industry.clone()),
            remark: Set(tenant.remark.clone()),
            subscription_plan: Set(tenant.subscription_plan.clone()),
            status: Set(Some("ON".to_string())),
            created_by: Set(tenant.created_by),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(db_status)?;
        let tenant_id = tenant_row.id;

        // 2. Copy the tenant-admin role template (protected, platform
        //    owned, ON) into the tenant.
        let template = sys_roles::Entity::find()
            .filter(
                sea_orm::Condition::all()
                    .add(sys_roles::Column::Code.eq(TENANT_ADMIN_TEMPLATE_ROLE_CODE))
                    .add(sys_roles::Column::Status.eq("ON"))
                    .add(sys_roles::Column::IsProtected.eq(true))
                    .add(
                        sea_orm::Condition::any()
                            .add(sys_roles::Column::TenantId.is_null())
                            .add(sys_roles::Column::TenantId.eq(0)),
                    ),
            )
            .one(&txn)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("tenant admin role template"))?;
        let template_permission_ids: Vec<i64> = sys_role_permissions::Entity::find()
            .filter(sys_role_permissions::Column::RoleId.eq(template.id))
            .all(&txn)
            .await
            .map_err(db_status)?
            .into_iter()
            .map(|p| p.permission_id)
            .collect();

        let role_row = sys_roles::ActiveModel {
            name: Set(Some(TENANT_ADMIN_ROLE_NAME.to_string())),
            code: Set(Some(TENANT_ADMIN_ROLE_CODE.to_string())),
            r#type: Set("TENANT".to_string()),
            is_protected: Set(true),
            tenant_id: Set(Some(tenant_id)),
            created_by: Set(Some(operator_id)),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(db_status)?;

        // Role metadata: not a template, points back at the role code it
        // was minted from; auto-sync, tenant scope.
        sys_role_metadata::ActiveModel {
            tenant_id: Set(Some(tenant_id)),
            role_id: Set(Some(role_row.id)),
            is_template: Set(Some(false)),
            template_for: Set(Some(TENANT_ADMIN_ROLE_CODE.to_string())),
            sync_policy: Set(Some("AUTO".to_string())),
            scope: Set(Some("TENANT".to_string())),
            created_by: Set(Some(operator_id)),
            created_at: Set(Some(now)),
            custom_overrides: Set(serde_json::json!({})),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(db_status)?;

        for pid in template_permission_ids {
            sys_role_permissions::ActiveModel {
                tenant_id: Set(Some(tenant_id)),
                role_id: Set(role_row.id),
                permission_id: Set(pid),
                status: Set("ON".to_string()),
                created_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }

        // 3. The admin user, bound to the copied role (the reference
        //    appends user.role_id to user.role_ids and dedupes).
        let admin_row = sys_users::ActiveModel {
            tenant_id: Set(Some(tenant_id)),
            username: Set(user.username.clone()),
            nickname: Set(user.nickname.clone()),
            realname: Set(user.realname.clone()),
            email: Set(user.email.clone()),
            mobile: Set(user.mobile.clone()),
            avatar: Set(user.avatar.clone()),
            status: Set(Some("NORMAL".to_string())),
            created_by: Set(user.created_by),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(db_status)?;

        let mut role_ids: Vec<i64> = Vec::new();
        if let Some(role_id) = user.role_id {
            role_ids.push(role_id);
        }
        for role_id in user.role_ids.iter().copied() {
            if !role_ids.contains(&role_id) {
                role_ids.push(role_id);
            }
        }
        for role_id in role_ids {
            sys_user_roles::ActiveModel {
                tenant_id: Set(Some(tenant_id)),
                user_id: Set(admin_row.id),
                role_id: Set(role_id),
                is_primary: Set(true),
                status: Set("ACTIVE".to_string()),
                assigned_at: Set(Some(now)),
                created_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }

        // 4. The bcrypt credential (USERNAME / PASSWORD_HASH, primary).
        insert_credential(
            &txn,
            tenant_id,
            admin_row.id,
            &admin_row.username.clone().unwrap_or_default(),
            &req.password,
        )
        .await?;

        // 5. Point the tenant at its admin user.
        sys_tenants::ActiveModel {
            id: Set(tenant_id),
            admin_user_id: Set(Some(admin_row.id)),
            ..Default::default()
        }
        .update(&txn)
        .await
        .map_err(db_status)?;

        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    /// 按域名解析租户 id（app BFF 匿名链路的 Host 归属）：domain 精确
    /// 匹配，未中按去端口主机名回退一次（开发前端恒带端口）；未匹配
    /// 返回 0，调用方据此 fail-closed。
    async fn resolve_tenant_by_domain(
        &self,
        request: Request<identityv1::ResolveTenantByDomainRequest>,
    ) -> Result<Response<identityv1::ResolveTenantByDomainResponse>, Status> {
        let domain = request.into_inner().domain;
        let lookup = |d: String| {
            sys_tenants::Entity::find()
                .filter(sys_tenants::Column::Domain.eq(d))
                .one(&self.state.db)
        };
        let mut row = lookup(domain.clone()).await.map_err(db_status)?;
        if row.is_none() {
            if let Some((host, _port)) = domain.split_once(':') {
                if !host.is_empty() {
                    row = lookup(host.to_string()).await.map_err(db_status)?;
                }
            }
        }
        Ok(Response::new(identityv1::ResolveTenantByDomainResponse {
            tenant_id: row.map(|r| r.id).unwrap_or(0),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use store::entities::sys_user_credentials;
    use identityv1::delete_tenant_request::QueryBy as DeleteBy;
    use identityv1::get_tenant_request::QueryBy as GetBy;
    use identityv1::tenant_service_server::TenantService as _;
    use identityv1::{
        CreateTenantRequest, CreateTenantWithAdminUserRequest, DeleteTenantRequest,
        GetTenantRequest, ResolveTenantByDomainRequest, TenantExistsRequest, UpdateTenantRequest,
    };
    use proto::proto::pagination::PagingRequest;

    // ── the fixtures ──────────────────────────────────────────────────

    fn tenant(id: i64) -> sys_tenants::Model {
        sys_tenants::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            name: Some(format!("tenant-{id}")),
            code: Some(format!("t{id}")),
            logo_url: None,
            domain: None,
            industry: None,
            admin_user_id: Some(7),
            status: Some("ON".into()),
            r#type: None,
            audit_status: Some("APPROVED".into()),
            subscription_at: None,
            unsubscribe_at: None,
            subscription_plan: Some("企业版".into()),
            expired_at: None,
        }
    }

    fn user(id: i64) -> sys_users::Model {
        sys_users::Model {
            id,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            remark: None,
            tenant_id: Some(id),
            username: Some(if id == 7 {
                "admin".into()
            } else {
                "alice".into()
            }),
            nickname: None,
            realname: None,
            email: None,
            mobile: None,
            telephone: None,
            avatar: None,
            address: None,
            region: None,
            description: None,
            gender: None,
            last_login_at: None,
            last_login_ip: None,
            locked_until: None,
            status: Some("NORMAL".into()),
        }
    }

    fn role(id: i64, code: &str, kind: &str, tenant_id: i64) -> sys_roles::Model {
        sys_roles::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            description: None,
            sort_order: None,
            tenant_id: Some(tenant_id),
            status: "ON".into(),
            name: Some("租户管理员".into()),
            code: Some(code.into()),
            is_protected: true,
            r#type: kind.into(),
            parent_id: None,
        }
    }

    fn role_permission(id: i64, role_id: i64, permission_id: i64) -> sys_role_permissions::Model {
        sys_role_permissions::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(0),
            status: "ON".into(),
            role_id,
            permission_id,
            effect: None,
            priority: None,
        }
    }

    fn role_metadata(role_id: i64) -> sys_role_metadata::Model {
        sys_role_metadata::Model {
            id: 1,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(5),
            role_id: Some(role_id),
            is_template: Some(false),
            template_for: Some("tenant:manager".into()),
            template_version: None,
            last_synced_version: None,
            last_synced_at: None,
            sync_policy: Some("AUTO".into()),
            scope: Some("TENANT".into()),
            custom_overrides: serde_json::json!({}),
        }
    }

    fn user_role(id: i64, user_id: i64, role_id: i64) -> sys_user_roles::Model {
        sys_user_roles::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(5),
            user_id,
            role_id,
            start_at: None,
            end_at: None,
            assigned_at: None,
            assigned_by: None,
            is_primary: true,
            status: "ACTIVE".into(),
        }
    }

    fn credential(id: i64, user_id: i64) -> sys_user_credentials::Model {
        sys_user_credentials::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(5),
            user_id: Some(user_id),
            identity_type: Some("USERNAME".into()),
            identifier: Some("alice".into()),
            credential_type: Some("PASSWORD_HASH".into()),
            credential: Some("hash".into()),
            is_primary: Some(true),
            status: Some("ENABLED".into()),
            extra_info: None,
            provider: None,
            provider_account_id: None,
            activate_token_hash: None,
            activate_token_expires_at: None,
            activate_token_used_at: None,
            reset_token_hash: None,
            reset_token_expires_at: None,
            reset_token_used_at: None,
        }
    }

    fn svc_of(state: &Arc<AppState>) -> TenantService {
        TenantService {
            state: Arc::clone(state),
        }
    }

    /// The statements executed so far as (sql, bound values), in order —
    /// drains the log.
    fn statements(db: &sea_orm::DatabaseConnection) -> Vec<(String, Vec<sea_orm::Value>)> {
        db.clone()
            .into_transaction_log()
            .iter()
            .flat_map(|t| t.statements())
            .map(|s| {
                (
                    s.sql.to_string(),
                    s.values.clone().map(|v| v.0).unwrap_or_default(),
                )
            })
            .collect()
    }

    fn has_string(values: &[sea_orm::Value], pred: impl Fn(&str) -> bool) -> bool {
        values.iter().any(|v| match v {
            sea_orm::Value::String(Some(s)) => pred(s),
            _ => false,
        })
    }

    fn has_bigint(values: &[sea_orm::Value], n: i64) -> bool {
        values
            .iter()
            .any(|v| matches!(v, sea_orm::Value::BigInt(Some(m)) if *m == n))
    }

    #[test]
    fn tenant_proto_maps_the_columns_with_the_fixed_discriminants() {
        let p = tenant_proto(tenant(3));
        assert_eq!(p.id, Some(3));
        assert_eq!(p.name.as_deref(), Some("tenant-3"));
        assert_eq!(p.code.as_deref(), Some("t3"));
        assert_eq!(p.admin_user_id, Some(7));
        assert_eq!(p.subscription_plan.as_deref(), Some("企业版"));
        // Any stored audit label reads as the approved ordinal.
        assert_eq!(p.audit_status, Some(1));
        assert_eq!(p.status, Some(1));
        assert_eq!(p.r#type, Some(1));
        assert!(p.created_at.is_none());
        assert_eq!(
            tenant_proto(sys_tenants::Model {
                audit_status: None,
                ..tenant(3)
            })
            .audit_status,
            None
        );
    }

    // ── list / count / get ────────────────────────────────────────────

    #[tokio::test]
    async fn list_backfills_the_admin_user_names() {
        let state = Script::new()
            .q([count_row(2)])
            .q([tenant(3), tenant(4)])
            .q([user(7)])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        assert_eq!(resp.items[0].name.as_deref(), Some("tenant-3"));
        assert_eq!(resp.items[0].code.as_deref(), Some("t3"));
        assert_eq!(resp.items[0].admin_user_id, Some(7));
        assert_eq!(resp.items[0].admin_user_name.as_deref(), Some("admin"));
        assert_eq!(sql_log(&state.db).len(), 3, "count, page, the name batch");

        // Tenants without an admin skip the lookup.
        let state = Script::new()
            .q([count_row(1)])
            .q([sys_tenants::Model {
                admin_user_id: None,
                audit_status: None,
                ..tenant(3)
            }])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].admin_user_id, None);
        assert_eq!(resp.items[0].admin_user_name, None);
        assert_eq!(resp.items[0].audit_status, None);
        assert_eq!(sql_log(&state.db).len(), 2);

        // The lookup is best-effort: a failing one leaves the name absent.
        let state = Script::new().q([count_row(1)]).q([tenant(3)]).state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].admin_user_id, Some(7));
        assert_eq!(resp.items[0].admin_user_name, None);

        // The page failing answers Internal.
        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = svc_of(&Script::new().q([count_row(4)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 4);
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_by_id_code_or_name() {
        let req = |q: Option<GetBy>| {
            Request::new(GetTenantRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new().q([tenant(3)]).q([user(7)]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(3))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert_eq!(got.admin_user_name.as_deref(), Some("admin"));
        assert_eq!(sql_log(&state.db).len(), 2);

        // The code and name forms ride their own columns; a missing admin
        // leaves the name absent (best-effort).
        let state = Script::new().q([tenant(3)]).none().state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Code("t3".into()))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.admin_user_name, None);
        assert!(sql_log(&state.db)[0].contains(r#""sys_tenants"."code" = $1"#));
        let state = Script::new().q([tenant(3)]).none().state();
        svc_of(&state)
            .get(req(Some(GetBy::Name("tenant-3".into()))))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].contains(r#""sys_tenants"."name" = $1"#));

        // No discriminator: a bad request.
        let err = svc_of(&state_bare()).get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        // A miss is not found; a failing lookup answers Internal.
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(GetBy::Id(3))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "tenant")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(3))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create / update / delete / exists ─────────────────────────────

    #[tokio::test]
    async fn create_inserts_the_tenant_row() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateTenantRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([tenant(5)]).state();
        let created = svc_of(&state)
            .create(Request::new(CreateTenantRequest {
                data: Some(identityv1::Tenant {
                    name: Some("ACME".into()),
                    code: Some("acme".into()),
                    domain: Some("acme.example.com".into()),
                    industry: Some("internet".into()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(5));
        assert_eq!(created.status, Some(1));
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"sys_tenants\""),
            "{}",
            stmts[0].0
        );
        assert!(has_string(&stmts[0].1, |s| s == "ON"), "{:?}", stmts[0].1);
        assert!(has_string(&stmts[0].1, |s| s == "acme"), "{:?}", stmts[0].1);

        // A nameless / codeless payload writes the empty strings.
        let state = Script::new().q([tenant(5)]).state();
        svc_of(&state)
            .create(Request::new(CreateTenantRequest {
                data: Some(identityv1::Tenant::default()),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert!(
            has_string(&stmts[0].1, |s| s.is_empty()),
            "{:?}",
            stmts[0].1
        );

        // A failing insert surfaces as Internal.
        let err = svc_of(&state_bare())
            .create(Request::new(CreateTenantRequest {
                data: Some(identityv1::Tenant::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_present_fields() {
        let state = Script::new().q([tenant(3)]).q([tenant(3)]).state();
        svc_of(&state)
            .update(Request::new(UpdateTenantRequest {
                id: 3,
                data: Some(identityv1::Tenant {
                    name: Some("ACME".into()),
                    domain: Some("acme.example.com".into()),
                    status: Some(1),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            stmts[0].0.contains(r#""sys_tenants"."id" = $1"#),
            "{}",
            stmts[0].0
        );
        assert!(
            stmts[1].0.starts_with("UPDATE \"sys_tenants\""),
            "{}",
            stmts[1].0
        );
        assert!(has_string(&stmts[1].1, |s| s == "ACME"), "{:?}", stmts[1].1);
        assert!(has_string(&stmts[1].1, |s| s == "ON"), "{:?}", stmts[1].1);

        // Any other status stores OFF.
        let state = Script::new().q([tenant(3)]).q([tenant(3)]).state();
        svc_of(&state)
            .update(Request::new(UpdateTenantRequest {
                id: 3,
                data: Some(identityv1::Tenant {
                    status: Some(2),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert!(has_string(&stmts[1].1, |s| s == "OFF"), "{:?}", stmts[1].1);

        // No data: the timestamp-only write.
        let state = Script::new().q([tenant(3)]).q([tenant(3)]).state();
        svc_of(&state)
            .update(Request::new(UpdateTenantRequest {
                id: 3,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);

        // A missing row is not found; a failing write answers Internal.
        let err = svc_of(&Script::new().none().state())
            .update(Request::new(UpdateTenantRequest {
                id: 3,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "tenant")
        );
        let err = svc_of(&Script::new().q([tenant(3)]).state())
            .update(Request::new(UpdateTenantRequest {
                id: 3,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = svc_of(&state_bare());
        let err = svc
            .delete(Request::new(DeleteTenantRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc
            .delete(Request::new(DeleteTenantRequest {
                query_by: Some(DeleteBy::Code("t3".into())),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeleteTenantRequest {
                query_by: Some(DeleteBy::Id(3)),
            }))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_tenants\""));
        let err = svc
            .delete(Request::new(DeleteTenantRequest {
                query_by: Some(DeleteBy::Id(3)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn tenant_exists_matches_the_code_or_the_name() {
        let state = Script::new().q([tenant(3)]).state();
        let resp = svc_of(&state)
            .tenant_exists(Request::new(TenantExistsRequest {
                code: "t3".into(),
                name: "tenant-3".into(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.exist);
        let log = sql_log(&state.db);
        assert!(
            log[0].contains(r#""sys_tenants"."code" = $1"#),
            "{}",
            log[0]
        );
        assert!(
            log[0].contains(r#""sys_tenants"."name" = $2"#),
            "{}",
            log[0]
        );
        let state = Script::new().none().state();
        assert!(
            !svc_of(&state)
                .tenant_exists(Request::new(TenantExistsRequest::default()))
                .await
                .unwrap()
                .into_inner()
                .exist
        );
        let err = svc_of(&state_bare())
            .tenant_exists(Request::new(TenantExistsRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create_tenant_with_admin_user ─────────────────────────────────

    #[tokio::test]
    async fn create_tenant_with_admin_user_runs_the_whole_chain_in_one_transaction() {
        let req = |tenant: Option<identityv1::Tenant>, user: Option<identityv1::User>| {
            let mut request = Request::new(CreateTenantWithAdminUserRequest {
                tenant,
                user,
                password: "s3cret".into(),
                // The payload's operator id is never trusted.
                operator_user_id: Some(999),
                ..Default::default()
            });
            request
                .metadata_mut()
                .insert("x-user-id", "42".parse().unwrap());
            request
        };
        let tenant_data = || identityv1::Tenant {
            name: Some("ACME".into()),
            code: Some("acme".into()),
            ..Default::default()
        };
        let user_data = || identityv1::User {
            username: Some("alice".into()),
            ..Default::default()
        };

        // Both halves of the payload are mandatory.
        let svc = svc_of(&state_bare());
        let err = svc
            .create_tenant_with_admin_user(req(None, Some(user_data())))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid parameter")
        );
        let err = svc
            .create_tenant_with_admin_user(req(Some(tenant_data()), None))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");
        // The duplicate probe only surfaces DB failures.
        let err = svc
            .create_tenant_with_admin_user(req(Some(tenant_data()), Some(user_data())))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // A missing template aborts the chain.
        let state = Script::new().none().q([tenant(5)]).none().state();
        let err = svc_of(&state)
            .create_tenant_with_admin_user(req(Some(tenant_data()), Some(user_data())))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "tenant admin role template")
        );

        // The happy chain: the duplicate probe, then one transaction.
        let state = Script::new()
            .none()
            .q([tenant(5)])
            .q([role(1, "template:tenant:manager", "TEMPLATE", 0)])
            .q([role_permission(1, 1, 100), role_permission(2, 1, 101)])
            .q([role(50, "tenant:manager", "TENANT", 5)])
            .q([role_metadata(50)])
            .q([role_permission(3, 50, 100)])
            .q([role_permission(4, 50, 101)])
            .q([user(9)])
            .q([user_role(1, 9, 77)])
            .q([user_role(2, 9, 50)])
            .q([credential(1, 9)])
            .q([sys_tenants::Model {
                admin_user_id: Some(9),
                ..tenant(5)
            }])
            .state();
        svc_of(&state)
            .create_tenant_with_admin_user(req(
                Some(tenant_data()),
                Some(identityv1::User {
                    role_id: Some(77),
                    role_ids: vec![50, 77],
                    ..user_data()
                }),
            ))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        let sql: Vec<&str> = stmts.iter().map(|s| s.0.as_str()).collect();
        // The probe outside, then thirteen statements inside the transaction.
        assert_eq!(stmts.len(), 15, "{sql:#?}");
        // The probe runs outside the transaction.
        assert!(sql[0].contains("\"sys_tenants\""), "{sql:#?}");
        assert_eq!(sql[1], "BEGIN");
        assert!(
            sql[2].starts_with("INSERT INTO \"sys_tenants\""),
            "{sql:#?}"
        );
        assert!(has_string(&stmts[2].1, |s| s == "ON"), "{:?}", stmts[2].1);
        // The template lookup pins the code, the ON status, the protected
        // flag and the platform scope.
        assert!(sql[3].contains("\"sys_roles\""), "{sql:#?}");
        assert!(
            has_string(&stmts[3].1, |s| s == "template:tenant:manager"),
            "{:?}",
            stmts[3].1
        );
        assert!(sql[3].contains("\"is_protected\" = "), "{sql:#?}");
        assert!(sql[4].contains("\"sys_role_permissions\""), "{sql:#?}");
        // The copied role is the tenant's manager, filed under the new
        // tenant and the metadata operator.
        assert!(sql[5].starts_with("INSERT INTO \"sys_roles\""), "{sql:#?}");
        assert!(
            has_string(&stmts[5].1, |s| s == "tenant:manager"),
            "{:?}",
            stmts[5].1
        );
        assert!(
            has_string(&stmts[5].1, |s| s == "TENANT"),
            "{:?}",
            stmts[5].1
        );
        assert!(
            has_bigint(&stmts[5].1, 5) && has_bigint(&stmts[5].1, 42),
            "{:?}",
            stmts[5].1
        );
        assert!(
            sql[6].starts_with("INSERT INTO \"sys_role_metadata\""),
            "{sql:#?}"
        );
        assert!(has_string(&stmts[6].1, |s| s == "AUTO"), "{:?}", stmts[6].1);
        // The template's permissions are copied into the new role.
        assert!(
            sql[7].starts_with("INSERT INTO \"sys_role_permissions\""),
            "{sql:#?}"
        );
        assert!(
            sql[8].starts_with("INSERT INTO \"sys_role_permissions\""),
            "{sql:#?}"
        );
        assert!(
            has_bigint(&stmts[7].1, 50) && has_bigint(&stmts[7].1, 100),
            "{:?}",
            stmts[7].1
        );
        assert!(
            has_bigint(&stmts[8].1, 50) && has_bigint(&stmts[8].1, 101),
            "{:?}",
            stmts[8].1
        );
        // The admin user is filed under the new tenant.
        assert!(sql[9].starts_with("INSERT INTO \"sys_users\""), "{sql:#?}");
        assert!(
            has_string(&stmts[9].1, |s| s == "alice"),
            "{:?}",
            stmts[9].1
        );
        assert!(has_bigint(&stmts[9].1, 5), "{:?}", stmts[9].1);
        // The singular role id leads, the plural set follows, deduplicated.
        assert!(
            sql[10].starts_with("INSERT INTO \"sys_user_roles\""),
            "{sql:#?}"
        );
        assert!(
            sql[11].starts_with("INSERT INTO \"sys_user_roles\""),
            "{sql:#?}"
        );
        assert!(has_bigint(&stmts[10].1, 77), "{:?}", stmts[10].1);
        assert!(has_bigint(&stmts[11].1, 50), "{:?}", stmts[11].1);
        // The credential carries a bcrypt hash, never the plaintext.
        assert!(
            sql[12].starts_with("INSERT INTO \"sys_user_credentials\""),
            "{sql:#?}"
        );
        assert!(
            has_string(&stmts[12].1, |s| s.starts_with("$2")),
            "{:?}",
            stmts[12].1
        );
        assert!(
            !has_string(&stmts[12].1, |s| s == "s3cret"),
            "{:?}",
            stmts[12].1
        );
        // The tenant points at its admin user.
        assert!(sql[13].starts_with("UPDATE \"sys_tenants\""), "{sql:#?}");
        assert_eq!(sql[14], "COMMIT");

        // An empty template permission set copies nothing; no requested
        // roles bind nothing.
        let state = Script::new()
            .none()
            .q([tenant(5)])
            .q([role(1, "template:tenant:manager", "TEMPLATE", 0)])
            .q(Vec::<sys_role_permissions::Model>::new())
            .q([role(50, "tenant:manager", "TENANT", 5)])
            .q([role_metadata(50)])
            .q([user(9)])
            .q([credential(1, 9)])
            .q([tenant(5)])
            .state();
        svc_of(&state)
            .create_tenant_with_admin_user(req(Some(tenant_data()), Some(user_data())))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(
            stmts.len(),
            11,
            "{:#?}",
            stmts.iter().map(|s| &s.0).collect::<Vec<_>>()
        );
        assert_eq!(stmts[10].0, "COMMIT");
        assert!(!stmts.iter().any(|s| s.0.contains("\"sys_user_roles\"")));

        // A failing statement mid-chain surfaces as Internal.
        let state = Script::new()
            .none()
            .q([tenant(5)])
            .q([role(1, "template:tenant:manager", "TEMPLATE", 0)])
            .state();
        let err = svc_of(&state)
            .create_tenant_with_admin_user(req(Some(tenant_data()), Some(user_data())))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── resolve_tenant_by_domain ──────────────────────────────────────

    #[tokio::test]
    async fn resolve_tenant_by_domain_falls_back_to_the_bare_host() {
        let req = |domain: &str| {
            Request::new(ResolveTenantByDomainRequest {
                domain: domain.into(),
            })
        };
        let state = Script::new().q([tenant(3)]).state();
        let resp = svc_of(&state)
            .resolve_tenant_by_domain(req("acme.example.com"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.tenant_id, 3);
        assert_eq!(sql_log(&state.db).len(), 1);

        // A miss on the full domain retries the host without the port.
        let state = Script::new().none().q([tenant(4)]).state();
        let resp = svc_of(&state)
            .resolve_tenant_by_domain(req("localhost:5173"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.tenant_id, 4);
        assert!(sql_log(&state.db)[1].contains(r#""sys_tenants"."domain" = $1"#));

        // An empty host never retries; no port, no retry either.
        let state = Script::new().none().state();
        let resp = svc_of(&state)
            .resolve_tenant_by_domain(req(":8080"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.tenant_id, 0);
        assert_eq!(sql_log(&state.db).len(), 1);
        let state = Script::new().none().state();
        let resp = svc_of(&state)
            .resolve_tenant_by_domain(req("unknown.example.com"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.tenant_id, 0);
        assert_eq!(sql_log(&state.db).len(), 1);

        // Either lookup failing surfaces as Internal.
        let err = svc_of(&state_bare())
            .resolve_tenant_by_domain(req("acme.example.com"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let err = svc_of(&Script::new().none().state())
            .resolve_tenant_by_domain(req("localhost:5173"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
