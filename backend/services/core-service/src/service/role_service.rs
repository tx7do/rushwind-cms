//! The role service — the complete role face: list/get plus create/
//! update/delete with the role-permission rebind, the parent-role
//! binding (the inheritance validation: child permissions ⊆ parent's
//! granted set, cycle detection, the three-state parent_id update,
//! child detach on delete), the user-role assignments and their guards
//! (CanAssignRole), mirroring the reference's role_service.go.

use std::collections::HashMap;
use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use tonic::{Request, Response, Status};

use crate::data::{role_metadata_repo, role_permission_repo, role_repo, user_role_repo};
use crate::service::constants::{is_reserved_role_code, PLATFORM_ADMIN_ROLE_CODE};
use crate::service::context::{operator_of, operator_tenant_id};
use crate::state::{bad, db_status, forbidden, not_found, ts_to_proto, AppState};
use store::entities::{sys_role_permissions, sys_roles, sys_tenants, sys_user_roles, sys_users};
use store::paging::fetch_paged;

use proto::proto::permission::service::v1 as permissionv1;

/// validateTargetUserTenant — platform/system callers pass; a tenant
/// operator may only touch same-tenant users. The reference's lookup is
/// tenant-predicated, so a cross-tenant user reads as not-found there.
async fn validate_target_user_tenant(
    db: &sea_orm::DatabaseConnection,
    caller_tenant_id: i64,
    target_user_id: i64,
) -> Result<sys_users::Model, Status> {
    let target = sys_users::Entity::find_by_id(target_user_id)
        .one(db)
        .await
        .map_err(db_status)?
        .ok_or_else(|| bad("target user not found"))?;
    if caller_tenant_id > 0 && target.tenant_id.unwrap_or(0) != caller_tenant_id {
        return Err(forbidden("cannot access a user in another tenant"));
    }
    Ok(target)
}

/// CanAssignRole — the role must be visible in the operator's tenant
/// scope, enabled, non-template, non-blocked-sync, and not the
/// platform-admin template.
async fn can_assign_role(
    db: &sea_orm::DatabaseConnection,
    caller_tenant_id: i64,
    role_id: i64,
) -> Result<(), Status> {
    let role = sys_roles::Entity::find_by_id(role_id)
        .one(db)
        .await
        .map_err(db_status)?;
    // the reference's tenant-predicated lookup hides cross-tenant roles
    if role.is_none()
        || (caller_tenant_id > 0
            && role
                .as_ref()
                .is_some_and(|r| r.tenant_id.unwrap_or(0) != caller_tenant_id))
    {
        return Err(not_found("role"));
    }
    let role = role.unwrap();
    if role.status != "ON" {
        return Err(forbidden("role is not enabled"));
    }
    let metadata = role_metadata_repo::role_metadata_by_role_id(db, role_id)
        .await?
        .ok_or_else(|| not_found("role metadata"))?;
    if metadata.is_template.unwrap_or(false) {
        return Err(forbidden("role template cannot be assigned"));
    }
    if metadata.sync_policy.as_deref() == Some("BLOCKED") {
        return Err(forbidden("blocked-sync role cannot be assigned"));
    }
    if metadata.template_for.as_deref() == Some(PLATFORM_ADMIN_ROLE_CODE) {
        return Err(forbidden("platform admin template role cannot be assigned"));
    }
    Ok(())
}

/// List/Get 回填 parentName 的批量底表：一次取齐本批角色的父角色。
/// 租户名批查（响应可读面；best-effort）。
async fn tenant_names_of(
    db: &sea_orm::DatabaseConnection,
    rows: &[sys_roles::Model],
) -> HashMap<i64, String> {
    let tenant_ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.tenant_id.filter(|v| *v > 0))
        .collect();
    if tenant_ids.is_empty() {
        return HashMap::new();
    }
    sys_tenants::Entity::find()
        .filter(sys_tenants::Column::Id.is_in(tenant_ids))
        .all(db)
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(|t| t.name.map(|n| (t.id, n)))
        .collect()
}

async fn parent_names_of(
    db: &sea_orm::DatabaseConnection,
    rows: &[sys_roles::Model],
) -> HashMap<i64, String> {
    let parent_ids: Vec<i64> = rows
        .iter()
        .filter_map(|r| r.parent_id.filter(|v| *v > 0))
        .collect();
    if parent_ids.is_empty() {
        return HashMap::new();
    }
    let parents = role_repo::roles_by_ids(db, &parent_ids)
        .await
        .unwrap_or_default();
    parents
        .into_iter()
        .filter_map(|p| p.name.map(|n| (p.id, n)))
        .collect()
}

pub(crate) fn role_proto(
    r: sys_roles::Model,
    parent_name: Option<String>,
    tenant_name: Option<String>,
) -> permissionv1::Role {
    permissionv1::Role {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        name: r.name,
        code: r.code,
        description: r.description,
        sort_order: r.sort_order.map(|v| v as u32),
        is_protected: Some(r.is_protected),
        r#type: Some(1),
        status: Some(1),
        parent_id: r.parent_id,
        parent_name,
        tenant_name,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

/// The binding row → protojson (status string → the proto enum ordinal).
fn user_role_proto(r: sys_user_roles::Model) -> permissionv1::UserRole {
    permissionv1::UserRole {
        id: Some(r.id),
        user_id: Some(r.user_id),
        tenant_id: r.tenant_id,
        role_id: Some(r.role_id),
        is_primary: Some(r.is_primary),
        status: Some(match r.status.as_str() {
            "PENDING" => 1,
            "ACTIVE" => 2,
            "DISABLED" => 3,
            "EXPIRED" => 4,
            _ => 0,
        }),
        assigned_at: r.assigned_at.and_then(ts_to_proto),
        assigned_by: r.assigned_by,
        start_at: r.start_at.and_then(ts_to_proto),
        end_at: r.end_at.and_then(ts_to_proto),
        created_by: r.created_by,
        ..Default::default()
    }
}

// ── Role writes ──────────────────────────────────────────────────────

pub struct RoleService {
    pub state: Arc<AppState>,
}

impl RoleService {
    /// validateParentBinding — 父子角色绑定的合法性（权限继承核心约束，
    /// 编辑时校验语义）。parent_id 为 0/空表示根角色，直接放行。校验：
    /// 1. 父角色存在；2. 父角色与本角色同租户（tenantID 为本角色归属租户，
    ///    Create 侧以操作者上下文折算）；3. wantPerms ⊆ 父角色已绑定权限集。
    ///
    /// role_id 为 0 表示 Create 场景（尚无自身 ID）。
    async fn validate_parent_binding(
        db: &sea_orm::DatabaseConnection,
        role_id: i64,
        parent_id: i64,
        tenant_id: i64,
        want_perms: &[i64],
    ) -> Result<(), Status> {
        let _ = role_id;
        if parent_id <= 0 {
            return Ok(());
        }
        let parent = role_repo::roles_by_id(db, parent_id)
            .await
            .map_err(|_| forbidden("parent role not found"))?;
        if parent.tenant_id.unwrap_or(0) != tenant_id {
            return Err(forbidden("parent role must belong to the same tenant"));
        }
        if want_perms.is_empty() {
            return Ok(());
        }
        let cap_set = role_permission_repo::permission_ids_by_role_ids(db, &[parent_id]).await?;
        let exceeding = want_perms.iter().filter(|id| !cap_set.contains(id)).count();
        if exceeding > 0 {
            return Err(forbidden(&format!(
                "{exceeding} permission(s) exceed the parent role's granted permission set"
            )));
        }
        Ok(())
    }

    /// ensureNoRoleCycle — 沿候选父角色上溯检测层级环（Update 改父时
    /// 调用）：若从候选父出发能回到自身，说明会成环，拒绝。上溯深度设
    /// 上限防脏数据死循环。
    async fn ensure_no_role_cycle(
        db: &sea_orm::DatabaseConnection,
        role_id: i64,
        parent_id: i64,
    ) -> Result<(), Status> {
        const MAX_DEPTH: usize = 32;
        let mut current = parent_id;
        for _ in 0..MAX_DEPTH {
            if current <= 0 {
                return Ok(());
            }
            if current == role_id {
                return Err(forbidden("circular role hierarchy detected"));
            }
            // 上溯链断裂（父角色不存在）不在此处报错，交给
            // validate_parent_binding。
            let Ok(parent) = role_repo::roles_by_id(db, current).await else {
                return Ok(());
            };
            current = parent.parent_id.unwrap_or(0);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl permissionv1::role_service_server::RoleService for RoleService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::ListRoleResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_roles::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let parent_names = parent_names_of(&self.state.db, &rows).await;
        let tenant_names = tenant_names_of(&self.state.db, &rows).await;
        Ok(Response::new(permissionv1::ListRoleResponse {
            items: rows
                .into_iter()
                .map(|r| {
                    let name = r.parent_id.and_then(|pid| parent_names.get(&pid).cloned());
                    let tenant = r.tenant_id.and_then(|tid| tenant_names.get(&tid).cloned());
                    role_proto(r, name, tenant)
                })
                .collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::CountRoleResponse>, Status> {
        use sea_orm::PaginatorTrait as _;
        let total = sys_roles::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(permissionv1::CountRoleResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<permissionv1::GetRoleRequest>,
    ) -> Result<Response<permissionv1::Role>, Status> {
        let req = request.into_inner();
        let Some(permissionv1::get_role_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = role_repo::roles_by_id(&self.state.db, id).await?;
        let parent_name = match row.parent_id.filter(|v| *v > 0) {
            Some(pid) => role_repo::roles_by_id(&self.state.db, pid)
                .await
                .ok()
                .and_then(|p| p.name),
            None => None,
        };
        let tenant_name = match row.tenant_id.filter(|v| *v > 0) {
            Some(tid) => sys_tenants::Entity::find_by_id(tid)
                .one(&self.state.db)
                .await
                .ok()
                .flatten()
                .and_then(|t| t.name),
            None => None,
        };
        Ok(Response::new(role_proto(row, parent_name, tenant_name)))
    }

    async fn create(
        &self,
        request: Request<permissionv1::CreateRoleRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // 租户操作者的归属租户以操作者上下文为准，载荷里的 tenant_id
        // 不可信——先取（into_inner 会消费 request）。
        let operator_tenant = operator_tenant_id(&request);
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // 角色码保留字校验：内置身份码（platform:* / template:* /
        // tenant:manager）在登录链路与鉴权引擎里按码值承载身份判定语义，
        // 用户自建角色不得占用，否则自建 platform:admin 再登录即可拿到
        // 平台管理员标志（越权）。
        if is_reserved_role_code(&data.code.clone().unwrap_or_default()) {
            return Err(bad("role code is reserved"));
        }
        // 父角色绑定校验（权限继承）。
        let role_tenant_id = match operator_tenant {
            v if v > 0 => v,
            _ => data.tenant_id.unwrap_or(0),
        };
        Self::validate_parent_binding(
            &self.state.db,
            0,
            data.parent_id.unwrap_or(0),
            role_tenant_id,
            &data.permissions,
        )
        .await?;

        let txn = self.state.db.begin().await.map_err(db_status)?;
        let row = sys_roles::ActiveModel {
            name: Set(Some(data.name.clone().unwrap_or_default())),
            code: Set(Some(data.code.clone().unwrap_or_default())),
            description: Set(data.description),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            is_protected: Set(data.is_protected.unwrap_or(false)),
            r#type: Set("SYSTEM".to_string()),
            status: Set("ON".to_string()),
            tenant_id: Set(data.tenant_id),
            parent_id: Set(data.parent_id.filter(|v| *v > 0)),
            created_at: Set(Some(store::now())),
            updated_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(db_status)?;
        for pid in &data.permissions {
            sys_role_permissions::ActiveModel {
                tenant_id: Set(row.tenant_id),
                role_id: Set(row.id),
                permission_id: Set(*pid),
                status: Set("ON".to_string()),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<permissionv1::UpdateRoleRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_roles::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("role"))?;

        // mask 声明探测：proto 字段名与 json_name 双探测；mask 为空/缺省
        // 视为全量更新（FilterByFieldMask 语义）——标量列全按载荷写，
        // 权限集按权威口径整表替换（与参照的 fullUpdate 分支一致）；
        // parent_id：显式声明走三态（mask 声明 + 载荷空 ⇒ 显式清空），
        // 全量更新走 SetNillable 口径（载荷 None 不动旧值），与参照的
        // updateParentID / hasMaskPath(nil)=true 组合一致。
        let paths = req
            .update_mask
            .as_ref()
            .map(|m| m.paths.as_slice())
            .unwrap_or_default();
        let full_update = paths.is_empty();
        let declares =
            |names: &[&str]| full_update || paths.iter().any(|p| names.contains(&p.as_str()));
        let perms_declared = declares(&["permissions"]);
        let parent_declared = paths.iter().any(|p| p == "parent_id" || p == "parentId");

        if let Some(data) = &req.data {
            // 角色码保留字校验：与 Create 同口径——普通角色的 code 可改，
            // 必须拦住改成内置身份码的路径。
            if let Some(code) = &data.code {
                if is_reserved_role_code(code) {
                    return Err(bad("role code is reserved"));
                }
            }
        }

        // 父角色绑定校验（权限继承，编辑时校验语义）：本次请求生效的父
        // 角色与权限集分别按"mask 是否声明"取舍——声明了取载荷，未声明
        // 取库中现值（改权限不动父、或换父不动权限，都要重新对齐约束）。
        // prost 的 repeated 字段不携带 presence：全量更新形态（编辑抽屉
        // 整表单提交）载荷权限集即权威口径（显式空数组=清空）。
        let effective_parent_id = if parent_declared || full_update {
            req.data.as_ref().and_then(|d| d.parent_id).unwrap_or(0)
        } else {
            row.parent_id.unwrap_or(0)
        };
        let effective_perms = if perms_declared {
            req.data
                .as_ref()
                .map(|d| d.permissions.clone())
                .unwrap_or_default()
        } else {
            role_permission_repo::permission_ids_by_role_ids(&self.state.db, &[row.id]).await?
        };
        if effective_parent_id > 0 {
            if parent_declared || full_update {
                Self::ensure_no_role_cycle(&self.state.db, req.id, effective_parent_id).await?;
            }
            Self::validate_parent_binding(
                &self.state.db,
                req.id,
                effective_parent_id,
                row.tenant_id.unwrap_or(0),
                &effective_perms,
            )
            .await?;
        }

        let txn = self.state.db.begin().await.map_err(db_status)?;

        // 权限绑定重写（ReplacePermissions）：mask 声明（或全量更新）即
        // 整表替换——先清后插，同一事务失败回滚。
        if perms_declared {
            sys_role_permissions::Entity::delete_many()
                .filter(sys_role_permissions::Column::RoleId.eq(req.id))
                .exec(&txn)
                .await
                .map_err(db_status)?;
            for pid in &effective_perms {
                sys_role_permissions::ActiveModel {
                    tenant_id: Set(row.tenant_id),
                    role_id: Set(req.id),
                    permission_id: Set(*pid),
                    status: Set("ON".to_string()),
                    created_at: Set(Some(store::now())),
                    ..Default::default()
                }
                .insert(&txn)
                .await
                .map_err(db_status)?;
            }
        }

        let mut a: sys_roles::ActiveModel = row.into();
        if let Some(data) = &req.data {
            if declares(&["name"]) {
                if let Some(v) = &data.name {
                    a.name = Set(Some(v.clone()));
                }
            }
            if declares(&["description"]) {
                if let Some(v) = &data.description {
                    a.description = Set(Some(v.clone()));
                }
            }
            if declares(&["sort_order", "sortOrder"]) {
                if let Some(v) = data.sort_order {
                    a.sort_order = Set(Some(v as i64));
                }
            }
            // parent_id：mask 显式声明走三态——载荷为 nil ⇒ 显式清空
            // （解除父子关系；SetNillable 对 nil 不动旧值，不特殊处理会
            // 导致"清空父角色"静默失效），载荷显式 0 表示降级为根角色，
            // 照常落库（本表无自引用外键）；全量更新走 SetNillable 口径
            // （载荷 None 不动旧值），与参照的分支组合一致。
            a.parent_id = if parent_declared {
                Set(data.parent_id.filter(|v| *v > 0))
            } else if full_update {
                match data.parent_id {
                    Some(v) => Set(Some(v)),
                    None => sea_orm::ActiveValue::NotSet,
                }
            } else {
                sea_orm::ActiveValue::NotSet
            };
        }
        a.updated_at = Set(Some(store::now()));
        a.update(&txn).await.map_err(db_status)?;
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<permissionv1::DeleteRoleRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        let Some(permissionv1::delete_role_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };

        let txn = self.state.db.begin().await.map_err(db_status)?;
        // 租户作用域：仅查询本租户角色，避免跨租户删他人角色（系统角色
        // tenant 为 NULL，租户操作者读不到即视为不存在）。行不存在（并发
        // 删除/重复删除）按 404 语义返回。
        let role = sys_roles::Entity::find_by_id(id)
            .one(&txn)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("role"))?;
        if caller_tenant_id > 0 && role.tenant_id.unwrap_or(0) != caller_tenant_id {
            return Err(not_found("role"));
        }

        // 保护角色禁止删除
        if role.is_protected {
            return Err(forbidden("protected role cannot be deleted"));
        }

        // 子角色自动解除父子关系（parent_id 置空），绑定权限保持不变——
        // 编辑时校验语义下子角色既有权限不因父角色删除而扩大，删除父角色
        // 无需先处理子角色。
        sys_roles::Entity::update_many()
            .filter(sys_roles::Column::ParentId.eq(id))
            .col_expr(
                sys_roles::Column::ParentId,
                sea_orm::sea_query::Expr::value(None::<i64>),
            )
            .exec(&txn)
            .await
            .map_err(db_status)?;

        // 删除角色记录 + 清理 sys_role_permissions / sys_user_roles 绑定
        //（同一事务，失败回滚）。
        sys_roles::Entity::delete_by_id(id)
            .exec(&txn)
            .await
            .map_err(db_status)?;
        let mut perms = sys_role_permissions::Entity::delete_many()
            .filter(sys_role_permissions::Column::RoleId.eq(id));
        if caller_tenant_id > 0 {
            perms = perms.filter(sys_role_permissions::Column::TenantId.eq(caller_tenant_id));
        }
        perms.exec(&txn).await.map_err(db_status)?;
        sys_user_roles::Entity::delete_many()
            .filter(sys_user_roles::Column::RoleId.eq(id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn list_role_codes_by_ids(
        &self,
        request: Request<permissionv1::ListRoleCodesByIdsRequest>,
    ) -> Result<Response<permissionv1::ListRoleCodesByIdsResponse>, Status> {
        let req = request.into_inner();
        let role_codes = role_repo::role_codes_by_ids(&self.state.db, &req.role_ids).await?;
        Ok(Response::new(permissionv1::ListRoleCodesByIdsResponse {
            role_codes,
        }))
    }

    async fn list_role_ids_by_codes(
        &self,
        request: Request<permissionv1::ListRoleIdsByCodesRequest>,
    ) -> Result<Response<permissionv1::ListRoleIdsByCodesResponse>, Status> {
        // role.code 仅在 (tenant_id, code) 维度唯一，平台上下文下按 code
        // 查询会跨租户返回所有匹配角色。仅允许具名租户上下文查询。
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        if caller_tenant_id == 0 {
            return Err(bad("tenant scope required to query role ids by codes"));
        }
        let role_ids =
            role_repo::role_ids_by_codes(&self.state.db, &req.role_codes, caller_tenant_id).await?;
        Ok(Response::new(permissionv1::ListRoleIdsByCodesResponse {
            role_ids,
        }))
    }

    async fn list_permission_ids(
        &self,
        request: Request<permissionv1::ListPermissionIdsRequest>,
    ) -> Result<Response<permissionv1::ListPermissionIdsResponse>, Status> {
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        let db = &self.state.db;
        let mut permission_ids: Vec<i64> = Vec::new();
        match req.query_by {
            Some(permissionv1::list_permission_ids_request::QueryBy::RoleId(role_id)) => {
                permission_ids =
                    role_permission_repo::permission_ids_by_role_ids(db, &[role_id]).await?;
            }
            Some(permissionv1::list_permission_ids_request::QueryBy::RoleCode(code)) => {
                if caller_tenant_id == 0 {
                    return Err(bad("tenant scope required to query role ids by codes"));
                }
                let role_ids = role_repo::role_ids_by_codes(db, &[code], caller_tenant_id).await?;
                permission_ids =
                    role_permission_repo::permission_ids_by_role_ids(db, &role_ids).await?;
            }
            Some(permissionv1::list_permission_ids_request::QueryBy::UserId(user_id)) => {
                // 校验目标用户归属当前调用者租户，避免跨租户枚举他人权限 ID
                validate_target_user_tenant(db, caller_tenant_id, user_id).await?;
                // the reference keeps expired bindings on this path
                let role_ids = user_role_repo::user_role_ids(db, user_id, true).await?;
                permission_ids =
                    role_permission_repo::permission_ids_by_role_ids(db, &role_ids).await?;
            }
            None => {
                if !req.role_ids.is_empty() {
                    permission_ids.extend(
                        role_permission_repo::permission_ids_by_role_ids(db, &req.role_ids).await?,
                    );
                }
                if !req.role_codes.is_empty() {
                    if caller_tenant_id == 0 {
                        return Err(bad("tenant scope required to query role ids by codes"));
                    }
                    let role_ids =
                        role_repo::role_ids_by_codes(db, &req.role_codes, caller_tenant_id).await?;
                    permission_ids.extend(
                        role_permission_repo::permission_ids_by_role_ids(db, &role_ids).await?,
                    );
                }
            }
        }
        Ok(Response::new(permissionv1::ListPermissionIdsResponse {
            permission_ids,
        }))
    }

    async fn list_user_role_i_ds(
        &self,
        request: Request<permissionv1::ListUserRoleIDsRequest>,
    ) -> Result<Response<permissionv1::ListUserRoleIDsResponse>, Status> {
        // 校验目标用户归属当前调用者租户，避免跨租户枚举他人角色 ID。
        // 仅 id 分支可查：用户名分支在参照实现里退化为 id=0，同样被
        // 目标用户校验拦下。
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        let user_id = match req.query_by {
            Some(permissionv1::list_user_role_i_ds_request::QueryBy::UserId(id)) => id,
            _ => 0,
        };
        validate_target_user_tenant(&self.state.db, caller_tenant_id, user_id).await?;
        // the reference keeps expired bindings on this path
        let role_ids = user_role_repo::user_role_ids(&self.state.db, user_id, true).await?;
        Ok(Response::new(permissionv1::ListUserRoleIDsResponse {
            role_ids,
        }))
    }

    async fn get_user_roles(
        &self,
        request: Request<permissionv1::GetUserRolesRequest>,
    ) -> Result<Response<permissionv1::GetUserRolesResponse>, Status> {
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        if req.user_id == 0 {
            return Err(bad("invalid parameter"));
        }
        // 校验目标用户归属当前调用者租户，避免跨租户枚举他人角色绑定
        validate_target_user_tenant(&self.state.db, caller_tenant_id, req.user_id).await?;
        let bindings =
            user_role_repo::user_roles_by_user_id(&self.state.db, req.user_id, req.include_expired)
                .await?;
        Ok(Response::new(permissionv1::GetUserRolesResponse {
            bindings: bindings.into_iter().map(user_role_proto).collect(),
        }))
    }

    async fn assign_roles_to_user(
        &self,
        request: Request<permissionv1::AssignRolesToUserRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // 操作人身份与租户必须从元数据推导，忽略客户端传入的
        // operator_id/tenant_id，防止越权将角色绑定写入他租户或伪造审计归属
        let operator_id = operator_of(&request)?;
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        if req.user_id == 0 || req.role_ids.is_empty() {
            return Err(bad("invalid parameter"));
        }
        // 校验目标用户归属当前调用者租户：平台上下文放行；租户用户仅可
        // 向本租户用户授权
        validate_target_user_tenant(&self.state.db, caller_tenant_id, req.user_id).await?;
        // 逐个校验角色可分配性（启用/非模板/非阻断/非平台管理员模板）
        for role_id in &req.role_ids {
            can_assign_role(&self.state.db, caller_tenant_id, *role_id).await?;
        }

        let now = store::now();
        let txn = self.state.db.begin().await.map_err(db_status)?;
        // Replace semantics: clear then bind（同事务，失败回滚）。
        sys_user_roles::Entity::delete_many()
            .filter(sys_user_roles::Column::UserId.eq(req.user_id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        for role_id in &req.role_ids {
            sys_user_roles::ActiveModel {
                tenant_id: Set(Some(caller_tenant_id)),
                user_id: Set(req.user_id),
                role_id: Set(*role_id),
                is_primary: Set(true),
                status: Set("ACTIVE".to_string()),
                assigned_by: Set(Some(operator_id)),
                assigned_at: Set(Some(now)),
                start_at: Set(Some(now)),
                created_by: Set(Some(operator_id)),
                created_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn unassign_roles_from_user(
        &self,
        request: Request<permissionv1::UnassignRolesFromUserRequest>,
    ) -> Result<Response<permissionv1::UnassignRolesFromUserResponse>, Status> {
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        if req.user_id == 0 || req.role_ids.is_empty() {
            return Err(bad("invalid parameter"));
        }
        // 租户作用域：仅删除本租户的 user_role 关联，避免跨租户剥权
        let mut query = sys_user_roles::Entity::delete_many()
            .filter(sys_user_roles::Column::UserId.eq(req.user_id))
            .filter(sys_user_roles::Column::RoleId.is_in(req.role_ids.iter().copied()));
        if caller_tenant_id > 0 {
            query = query.filter(sys_user_roles::Column::TenantId.eq(caller_tenant_id));
        }
        query.exec(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(permissionv1::UnassignRolesFromUserResponse {
            removed_role_ids: req.role_ids,
            not_found_role_ids: Vec::new(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    /// A role row under tenant 3, bound to the given parent.
    fn role(parent_id: Option<i64>) -> sys_roles::Model {
        sys_roles::Model {
            id: 11,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            description: Some("d".into()),
            sort_order: Some(7),
            tenant_id: Some(3),
            status: "ON".into(),
            name: Some("编辑".into()),
            code: Some("editor".into()),
            is_protected: true,
            r#type: "SYSTEM".into(),
            parent_id,
        }
    }

    #[test]
    fn role_proto_maps_the_row_with_the_parent_backfill() {
        let p = role_proto(role(Some(4)), Some("父角色".into()), None);
        assert_eq!(p.id, Some(11));
        assert_eq!(p.tenant_id, Some(3));
        assert_eq!(p.name.as_deref(), Some("编辑"));
        assert_eq!(p.code.as_deref(), Some("editor"));
        assert_eq!(p.description.as_deref(), Some("d"));
        assert_eq!(p.sort_order, Some(7));
        assert_eq!(p.is_protected, Some(true));
        assert_eq!(p.parent_id, Some(4));
        assert_eq!(p.parent_name.as_deref(), Some("父角色"));
        assert!(p.created_at.is_none());
        // The discriminants every role reads as, whatever the columns carry.
        assert_eq!(p.r#type, Some(1));
        assert_eq!(p.status, Some(1));

        // A root role: no parent, and the name backfill is simply absent.
        let p = role_proto(role(None), None, None);
        assert_eq!(p.parent_id, None);
        assert_eq!(p.parent_name, None);
    }

    #[test]
    fn user_role_proto_maps_the_status_names_onto_the_proto_ordinals() {
        fn binding(status: &str) -> sys_user_roles::Model {
            sys_user_roles::Model {
                id: 1,
                created_at: None,
                updated_at: None,
                deleted_at: None,
                created_by: None,
                updated_by: None,
                deleted_by: None,
                tenant_id: Some(2),
                user_id: 9,
                role_id: 4,
                start_at: None,
                end_at: None,
                assigned_at: None,
                assigned_by: Some(77),
                is_primary: true,
                status: status.into(),
            }
        }
        // Each stored label lands on the proto value of the same name.
        for name in ["PENDING", "ACTIVE", "DISABLED", "EXPIRED"] {
            let p = user_role_proto(binding(name));
            assert_eq!(
                p.status,
                permissionv1::user_role::Status::from_str_name(name).map(|v| v as i32),
                "{name}"
            );
        }
        // An unknown label reads as the unspecified ordinal.
        assert_eq!(user_role_proto(binding("weird")).status, Some(0));

        let p = user_role_proto(binding("ACTIVE"));
        assert_eq!(p.id, Some(1));
        assert_eq!(p.user_id, Some(9));
        assert_eq!(p.role_id, Some(4));
        assert_eq!(p.tenant_id, Some(2));
        assert_eq!(p.is_primary, Some(true));
        assert_eq!(p.assigned_by, Some(77));
        assert!(p.assigned_at.is_none());
        assert!(p.start_at.is_none());
        assert!(p.end_at.is_none());

        // The three time columns ride through the timestamp bridge.
        let at = chrono::Utc
            .with_ymd_and_hms(2026, 11, 23, 8, 0, 0)
            .unwrap()
            .fixed_offset();
        let p = user_role_proto(sys_user_roles::Model {
            start_at: Some(at),
            end_at: Some(at),
            assigned_at: Some(at),
            ..binding("ACTIVE")
        });
        assert_eq!(p.assigned_at, ts_to_proto(at));
        assert_eq!(p.start_at, ts_to_proto(at));
        assert_eq!(p.end_at, ts_to_proto(at));
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use permissionv1::delete_role_request::QueryBy as DeleteBy;
    use permissionv1::get_role_request::QueryBy as GetBy;
    use permissionv1::list_permission_ids_request::QueryBy as PermsBy;
    use permissionv1::list_user_role_i_ds_request::QueryBy as UserRolesBy;
    use permissionv1::role_service_server::RoleService as _;
    use permissionv1::{
        AssignRolesToUserRequest, CreateRoleRequest, DeleteRoleRequest, GetRoleRequest,
        GetUserRolesRequest, ListPermissionIdsRequest, ListRoleCodesByIdsRequest,
        ListRoleIdsByCodesRequest, ListUserRoleIDsRequest, UnassignRolesFromUserRequest,
        UpdateRoleRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use store::entities::sys_role_metadata;

    // ── the fixtures ──────────────────────────────────────────────────

    fn role(id: i64, tenant_id: i64, parent_id: Option<i64>) -> sys_roles::Model {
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
            name: Some(format!("角色{id}")),
            code: Some(format!("role-{id}")),
            is_protected: false,
            r#type: "SYSTEM".into(),
            parent_id,
        }
    }

    fn user(id: i64, tenant_id: i64) -> sys_users::Model {
        sys_users::Model {
            id,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            remark: None,
            tenant_id: Some(tenant_id),
            username: Some("alice".into()),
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
            name: Some("ACME".into()),
            code: Some("acme".into()),
            logo_url: None,
            domain: None,
            industry: None,
            admin_user_id: None,
            status: Some("ON".into()),
            r#type: None,
            audit_status: None,
            subscription_at: None,
            unsubscribe_at: None,
            subscription_plan: None,
            expired_at: None,
        }
    }

    fn metadata(
        role_id: i64,
        is_template: Option<bool>,
        sync_policy: Option<&str>,
        template_for: Option<&str>,
    ) -> sys_role_metadata::Model {
        sys_role_metadata::Model {
            id: 1,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(3),
            role_id: Some(role_id),
            is_template,
            template_for: template_for.map(str::to_string),
            template_version: None,
            last_synced_version: None,
            last_synced_at: None,
            sync_policy: sync_policy.map(str::to_string),
            scope: Some("TENANT".into()),
            custom_overrides: serde_json::json!({}),
        }
    }

    fn permission(role_id: i64, permission_id: i64) -> sys_role_permissions::Model {
        sys_role_permissions::Model {
            id: 1,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(3),
            status: "ON".into(),
            role_id,
            permission_id,
            effect: None,
            priority: None,
        }
    }

    fn binding(id: i64, user_id: i64, role_id: i64) -> sys_user_roles::Model {
        sys_user_roles::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(3),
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

    fn svc_of(state: &Arc<AppState>) -> RoleService {
        RoleService {
            state: Arc::clone(state),
        }
    }

    fn with_headers<T>(
        mut request: Request<T>,
        headers: &[(&'static str, &'static str)],
    ) -> Request<T> {
        for (name, value) in headers {
            request.metadata_mut().insert(*name, value.parse().unwrap());
        }
        request
    }

    fn mask(paths: &[&str]) -> Option<pbjson_types::FieldMask> {
        Some(pbjson_types::FieldMask {
            paths: paths.iter().map(|p| p.to_string()).collect(),
        })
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

    // ── list / count / get ────────────────────────────────────────────

    #[tokio::test]
    async fn list_backfills_the_parent_and_tenant_names() {
        // A child role under a named tenant, and a root platform role.
        let state = Script::new()
            .q([count_row(2)])
            .q([role(11, 3, Some(10)), role(20, 0, None)])
            .q([role(10, 3, None)])
            .q([tenant(3)])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        assert_eq!(resp.items[0].parent_id, Some(10));
        assert_eq!(resp.items[0].parent_name.as_deref(), Some("角色10"));
        assert_eq!(resp.items[0].tenant_name.as_deref(), Some("ACME"));
        assert_eq!(resp.items[1].parent_name, None);
        assert_eq!(resp.items[1].tenant_name, None, "tenant 0 is the platform");
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert!(log[2].contains("\"sys_roles\""), "{}", log[2]);
        assert!(log[3].contains("\"sys_tenants\""), "{}", log[3]);

        // Root platform roles: only the count and the page.
        let state = Script::new()
            .q([count_row(1)])
            .q([role(20, 0, None)])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].parent_id, None);
        assert_eq!(sql_log(&state.db).len(), 2);

        // Both lookups are best-effort.
        let state = Script::new()
            .q([count_row(1)])
            .q([role(11, 3, Some(10))])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].parent_name, None);
        assert_eq!(resp.items[0].tenant_name, None);

        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = svc_of(&Script::new().q([count_row(5)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 5);
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_loads_the_role_with_its_parent_and_tenant_names() {
        let req = |q: Option<GetBy>| {
            Request::new(GetRoleRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new()
            .q([role(11, 3, Some(10))])
            .q([role(10, 3, None)])
            .q([tenant(3)])
            .state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(11))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(11));
        assert_eq!(got.code.as_deref(), Some("role-11"));
        assert_eq!(got.parent_name.as_deref(), Some("角色10"));
        assert_eq!(got.tenant_name.as_deref(), Some("ACME"));
        assert_eq!(sql_log(&state.db).len(), 3);

        // A root role skips the parent lookup; a platform role skips the
        // tenant lookup.
        let state = Script::new().q([role(11, 0, None)]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(11))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((got.parent_name, got.tenant_name), (None, None));
        assert_eq!(sql_log(&state.db).len(), 1);
        // The name lookups are best-effort.
        let state = Script::new().q([role(11, 3, Some(10))]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(11))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((got.parent_name, got.tenant_name), (None, None));

        // Only the id discriminator is honoured.
        let err = svc_of(&state_bare()).get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Code("role-11".into()))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");
        // A miss is not found; a failing lookup answers Internal.
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(GetBy::Id(11))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "roles not found")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(11))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_validates_the_code_the_parent_and_the_permissions() {
        let data = |code: &str, tenant_id: i64, parent_id: Option<i64>, perms: Vec<i64>| {
            permissionv1::Role {
                code: Some(code.into()),
                name: Some("编辑".into()),
                tenant_id: Some(tenant_id),
                parent_id,
                permissions: perms,
                ..Default::default()
            }
        };
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateRoleRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        // The reserved identity codes are refused before any lookup.
        for code in [
            "platform:admin",
            "platform:anything",
            "template:tenant:manager",
            "tenant:manager",
        ] {
            let err = svc
                .create(Request::new(CreateRoleRequest {
                    data: Some(data(code, 3, None, vec![])),
                }))
                .await
                .unwrap_err();
            assert_eq!(
                (err.code(), err.message()),
                (tonic::Code::InvalidArgument, "role code is reserved"),
                "{code}"
            );
        }
        // A missing parent — or a failing parent lookup — is forbidden.
        let err = svc
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 3, Some(10), vec![])),
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::PermissionDenied, "parent role not found")
        );
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 3, Some(10), vec![])),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "parent role not found");
        // A parent in another tenant is refused.
        let state = Script::new().q([role(10, 2, None)]).state();
        let err = svc_of(&state)
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 3, Some(10), vec![])),
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "parent role must belong to the same tenant"
            )
        );
        // A tenant operator's scope wins over the payload's tenant.
        let state = Script::new()
            .q([role(10, 3, None)])
            .q([role(50, 9, Some(10))])
            .state();
        let request = with_headers(
            Request::new(CreateRoleRequest {
                data: Some(data("editor", 9, Some(10), vec![])),
            }),
            &[("x-tenant-id", "3")],
        );
        svc_of(&state).create(request).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(
            log.len(),
            4,
            "the parent check, then BEGIN / insert / COMMIT"
        );
        assert_eq!(log[1], "BEGIN");
        assert!(
            log[2].starts_with("INSERT INTO \"sys_roles\""),
            "{}",
            log[2]
        );

        // Permissions beyond the parent's granted set are refused, counted.
        let state = Script::new()
            .q([role(10, 3, None)])
            .q([permission(10, 100)])
            .state();
        let err = svc_of(&state)
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 3, Some(10), vec![100, 101, 102])),
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "2 permission(s) exceed the parent role's granted permission set"
            )
        );
        assert!(
            sql_log(&state.db)[1].contains("\"sys_role_permissions\""),
            "the cap check reads the parent's bindings"
        );

        // The happy path: both checks, then the role and its permissions
        // in one transaction.
        let state = Script::new()
            .q([role(10, 3, None)])
            .q([permission(10, 100), permission(10, 101)])
            .q([role(50, 3, Some(10))])
            .q([permission(50, 100)])
            .q([permission(50, 101)])
            .state();
        svc_of(&state)
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 3, Some(10), vec![100, 101])),
            }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 7);
        assert!(log[0].contains("\"sys_roles\""), "{}", log[0]);
        assert!(log[1].contains("\"sys_role_permissions\""), "{}", log[1]);
        assert_eq!(log[2], "BEGIN");
        assert!(
            log[3].starts_with("INSERT INTO \"sys_roles\""),
            "{}",
            log[3]
        );
        assert!(
            log[4].starts_with("INSERT INTO \"sys_role_permissions\""),
            "{}",
            log[4]
        );
        assert!(
            log[5].starts_with("INSERT INTO \"sys_role_permissions\""),
            "{}",
            log[5]
        );
        assert_eq!(log[6], "COMMIT");

        // A root role skips both checks; a zero parent is stored as none.
        let state = Script::new()
            .q([role(50, 0, None)])
            .q([permission(50, 1)])
            .state();
        svc_of(&state)
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 0, Some(0), vec![1])),
            }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4);
        assert_eq!(log[0], "BEGIN");

        // A failing insert surfaces as Internal.
        let err = svc_of(&Script::new().state())
            .create(Request::new(CreateRoleRequest {
                data: Some(data("editor", 0, None, vec![])),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── update ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn update_follows_the_mask_the_parent_rules_and_the_permission_cap() {
        let root = || role(11, 3, None);
        let update = |id: i64, data: Option<permissionv1::Role>, paths: Option<&[&str]>| {
            Request::new(UpdateRoleRequest {
                id,
                data,
                update_mask: paths.and_then(mask),
                ..Default::default()
            })
        };

        // A missing row is not found; a reserved code is refused.
        let err = svc_of(&Script::new().none().state())
            .update(update(11, None, None))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "role"));
        let err = svc_of(&Script::new().q([root()]).state())
            .update(update(
                11,
                Some(permissionv1::Role {
                    code: Some("platform:admin".into()),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "role code is reserved")
        );

        // A full update without data replaces the permission set with the
        // empty one (clear, nothing to insert) and writes the timestamp.
        let state = Script::new().q([root()]).exec(1).q([root()]).state();
        svc_of(&state).update(update(11, None, None)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 5);
        assert_eq!(log[1], "BEGIN");
        assert!(
            log[2].starts_with("DELETE FROM \"sys_role_permissions\""),
            "{}",
            log[2]
        );
        assert!(log[3].starts_with("UPDATE \"sys_roles\""), "{}", log[3]);
        assert_eq!(log[4], "COMMIT");

        // A mask that names only the description keeps the permissions
        // (read for the cap check, never rewritten) and skips the name.
        let state = Script::new()
            .q([root()])
            .q([permission(11, 100)])
            .q([root()])
            .state();
        svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    name: Some("改名".into()),
                    description: Some("d".into()),
                    ..Default::default()
                }),
                Some(&["description"]),
            ))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 5);
        assert!(
            stmts[1].0.contains("\"sys_role_permissions\""),
            "{}",
            stmts[1].0
        );
        assert_eq!(stmts[2].0, "BEGIN");
        assert!(stmts[3].0.contains("\"description\" = "), "{}", stmts[3].0);
        assert!(!stmts[3].0.contains("\"name\" = "), "{}", stmts[3].0);

        // The camel spellings of the mask paths select the same columns.
        let state = Script::new()
            .q([root()])
            .q([permission(11, 100)])
            .q([root()])
            .state();
        svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    name: Some("改名".into()),
                    sort_order: Some(4),
                    ..Default::default()
                }),
                Some(&["name", "sortOrder"]),
            ))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert!(
            stmts[3].0.contains("\"name\" = ") && stmts[3].0.contains("\"sort_order\" = "),
            "{}",
            stmts[3].0
        );

        // Declaring parent_id without a payload value clears the parent —
        // and a root target needs no cycle or cap check.
        let state = Script::new()
            .q([role(11, 3, Some(12))])
            .q([permission(11, 100)])
            .q([root()])
            .state();
        svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role::default()),
                Some(&["parentId"]),
            ))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 5);
        assert!(stmts[3].0.contains("\"parent_id\" = "), "{}", stmts[3].0);

        // A full update that names a parent runs the cycle check and the
        // cap check before the write.
        let parent = || role(12, 3, None);
        let state = Script::new()
            .q([root()])
            .q([parent()])
            .q([parent()])
            .exec(1)
            .q([role(11, 3, Some(12))])
            .state();
        svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(12),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 7);
        assert!(
            stmts[1].0.contains("\"sys_roles\"") && stmts[2].0.contains("\"sys_roles\""),
            "the cycle walk, then the parent check"
        );
        assert!(
            stmts[5].0.starts_with("UPDATE \"sys_roles\""),
            "{}",
            stmts[5].0
        );

        // Cycles: the own id directly, or anywhere up the chain.
        let state = Script::new().q([root()]).state();
        let err = svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(11),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "circular role hierarchy detected"
            )
        );
        let state = Script::new()
            .q([root()])
            .q([role(13, 3, Some(12))])
            .q([role(12, 3, Some(11))])
            .state();
        let err = svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(13),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "circular role hierarchy detected");
        assert_eq!(sql_log(&state.db).len(), 3, "the walk stops at the hit");

        // A broken chain is not an error here — the parent check decides.
        let state = Script::new()
            .q([root()])
            .q([role(12, 3, Some(99))])
            .q_err(db_err())
            .q([role(12, 3, Some(99))])
            .exec(1)
            .q([role(11, 3, Some(12))])
            .state();
        svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(12),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 8);

        // The cap check counts the permissions beyond the parent's set.
        let state = Script::new()
            .q([root()])
            .q([parent()])
            .q([parent()])
            .q([permission(12, 100)])
            .state();
        let err = svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(12),
                    permissions: vec![100, 101, 102],
                    ..Default::default()
                }),
                Some(&["permissions", "parentId"]),
            ))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "2 permission(s) exceed the parent role's granted permission set"
            )
        );
        // A parent in another tenant, or gone altogether, is refused.
        let foreign = || role(12, 9, None);
        let state = Script::new()
            .q([root()])
            .q([foreign()])
            .q([foreign()])
            .state();
        let err = svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(12),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "parent role must belong to the same tenant");
        let state = Script::new().q([root()]).none().state();
        let err = svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    parent_id: Some(12),
                    ..Default::default()
                }),
                None,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "parent role not found");

        // A failing write, or a failing permission read, surfaces as Internal.
        let state = Script::new().q([root()]).exec(1).state();
        let err = svc_of(&state)
            .update(update(11, None, None))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let state = Script::new().q([root()]).state();
        let err = svc_of(&state)
            .update(update(
                11,
                Some(permissionv1::Role {
                    name: Some("x".into()),
                    ..Default::default()
                }),
                Some(&["name"]),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── delete ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn delete_scopes_the_tenant_and_protects_the_role() {
        let req = |q: Option<DeleteBy>, tenant: &'static str| {
            with_headers(
                Request::new(DeleteRoleRequest { query_by: q }),
                &[("x-tenant-id", tenant)],
            )
        };
        let svc = svc_of(&state_bare());
        let err = svc.delete(req(None, "0")).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        for q in [DeleteBy::Code("role-11".into()), DeleteBy::TenantId(3)] {
            let err = svc.delete(req(Some(q), "0")).await.unwrap_err();
            assert_eq!(err.message(), "query_by required");
        }
        // A missing role is not found.
        let err = svc_of(&Script::new().none().state())
            .delete(req(Some(DeleteBy::Id(11)), "0"))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "role"));
        // A tenant operator cannot see another tenant's role.
        let err = svc_of(&Script::new().q([role(11, 2, None)]).state())
            .delete(req(Some(DeleteBy::Id(11)), "3"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "role");
        // A protected role survives.
        let protected = sys_roles::Model {
            is_protected: true,
            ..role(11, 3, None)
        };
        let err = svc_of(&Script::new().q([protected]).state())
            .delete(req(Some(DeleteBy::Id(11)), "3"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "protected role cannot be deleted"
            )
        );

        // The cascade: children detach, then the role and both binding
        // tables go — the permission cleanup scoped to the tenant.
        let state = Script::new()
            .q([role(11, 3, None)])
            .exec(1)
            .exec(1)
            .exec(1)
            .exec(1)
            .state();
        svc_of(&state)
            .delete(req(Some(DeleteBy::Id(11)), "3"))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 7);
        assert_eq!(log[0], "BEGIN");
        assert!(log[2].starts_with("UPDATE \"sys_roles\""), "{}", log[2]);
        assert!(log[2].contains("\"parent_id\" = "), "{}", log[2]);
        assert!(
            log[3].starts_with("DELETE FROM \"sys_roles\""),
            "{}",
            log[3]
        );
        assert!(
            log[4].starts_with("DELETE FROM \"sys_role_permissions\""),
            "{}",
            log[4]
        );
        assert!(log[4].contains("\"tenant_id\" = "), "{}", log[4]);
        assert!(
            log[5].starts_with("DELETE FROM \"sys_user_roles\""),
            "{}",
            log[5]
        );
        assert_eq!(log[6], "COMMIT");
        // Platform callers clean the permissions unscoped.
        let state = Script::new()
            .q([role(11, 0, None)])
            .exec(1)
            .exec(1)
            .exec(1)
            .exec(1)
            .state();
        svc_of(&state)
            .delete(req(Some(DeleteBy::Id(11)), "0"))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert!(!log[4].contains("\"tenant_id\" = "), "{}", log[4]);
        // A failing statement surfaces as Internal.
        let state = Script::new().q([role(11, 3, None)]).state();
        let err = svc_of(&state)
            .delete(req(Some(DeleteBy::Id(11)), "3"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── the code / id lookups ─────────────────────────────────────────

    #[tokio::test]
    async fn code_and_id_lookups_short_circuit_on_empty_input() {
        let state = Script::new().state();
        let resp = svc_of(&state)
            .list_role_codes_by_ids(Request::new(ListRoleCodesByIdsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.role_codes.is_empty());
        assert!(sql_log(&state.db).is_empty());
        // Codeless rows contribute nothing.
        let state = Script::new()
            .q([
                role(11, 3, None),
                sys_roles::Model {
                    code: None,
                    ..role(12, 3, None)
                },
            ])
            .state();
        let resp = svc_of(&state)
            .list_role_codes_by_ids(Request::new(ListRoleCodesByIdsRequest {
                role_ids: vec![11, 12],
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.role_codes, ["role-11"]);
        let err = svc_of(&state_bare())
            .list_role_codes_by_ids(Request::new(ListRoleCodesByIdsRequest {
                role_ids: vec![11],
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // The ids-by-codes face requires a named tenant.
        let codes = |codes: Vec<&str>| ListRoleIdsByCodesRequest {
            role_codes: codes.into_iter().map(str::to_string).collect(),
        };
        let err = svc_of(&state_bare())
            .list_role_ids_by_codes(Request::new(codes(vec!["role-11"])))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::InvalidArgument,
                "tenant scope required to query role ids by codes"
            )
        );
        let request = with_headers(Request::new(codes(vec![])), &[("x-tenant-id", "3")]);
        let resp = svc_of(&Script::new().state())
            .list_role_ids_by_codes(request)
            .await
            .unwrap()
            .into_inner();
        assert!(resp.role_ids.is_empty());
        let state = Script::new().q([role(11, 3, None)]).state();
        let request = with_headers(
            Request::new(codes(vec!["role-11"])),
            &[("x-tenant-id", "3")],
        );
        let resp = svc_of(&state)
            .list_role_ids_by_codes(request)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.role_ids, [11]);
        assert!(sql_log(&state.db)[0].contains("\"tenant_id\" = "));
        let request = with_headers(
            Request::new(codes(vec!["role-11"])),
            &[("x-tenant-id", "3")],
        );
        let err = svc_of(&state_bare())
            .list_role_ids_by_codes(request)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_permission_ids_resolves_roles_codes_and_users() {
        let by = |q: Option<PermsBy>| ListPermissionIdsRequest {
            query_by: q,
            ..Default::default()
        };
        // By role id.
        let state = Script::new()
            .q([permission(11, 100), permission(11, 101)])
            .state();
        let resp = svc_of(&state)
            .list_permission_ids(Request::new(by(Some(PermsBy::RoleId(11)))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.permission_ids, [100, 101]);
        // By role code: a named tenant is required.
        let err = svc_of(&state_bare())
            .list_permission_ids(Request::new(by(Some(PermsBy::RoleCode("role-11".into())))))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "tenant scope required to query role ids by codes"
        );
        let state = Script::new()
            .q([role(11, 3, None)])
            .q([permission(11, 100)])
            .state();
        let request = with_headers(
            Request::new(by(Some(PermsBy::RoleCode("role-11".into())))),
            &[("x-tenant-id", "3")],
        );
        let resp = svc_of(&state)
            .list_permission_ids(request)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.permission_ids, [100]);
        // By user: the target must exist and sit in the caller's tenant.
        let err = svc_of(&Script::new().none().state())
            .list_permission_ids(Request::new(by(Some(PermsBy::UserId(7)))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "target user not found")
        );
        let request = with_headers(
            Request::new(by(Some(PermsBy::UserId(7)))),
            &[("x-tenant-id", "3")],
        );
        let err = svc_of(&Script::new().q([user(7, 2)]).state())
            .list_permission_ids(request)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "cannot access a user in another tenant"
            )
        );
        // Expired bindings are kept on this path.
        let state = Script::new()
            .q([user(7, 3)])
            .q([binding(1, 7, 11)])
            .q([permission(11, 100)])
            .state();
        let request = with_headers(
            Request::new(by(Some(PermsBy::UserId(7)))),
            &[("x-tenant-id", "3")],
        );
        let resp = svc_of(&state)
            .list_permission_ids(request)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.permission_ids, [100]);
        assert!(
            !sql_log(&state.db)[1]
                .split("WHERE")
                .nth(1)
                .unwrap_or("")
                .contains("\"end_at\""),
            "expired ride through"
        );
        // By neither: the role-id and role-code lists both feed the answer.
        let state = Script::new().state();
        let resp = svc_of(&state)
            .list_permission_ids(Request::new(by(None)))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.permission_ids.is_empty());
        assert!(sql_log(&state.db).is_empty());
        let state = Script::new().q([permission(11, 100)]).state();
        let resp = svc_of(&state)
            .list_permission_ids(Request::new(ListPermissionIdsRequest {
                role_ids: vec![11],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.permission_ids, [100]);
        let err = svc_of(&state_bare())
            .list_permission_ids(Request::new(ListPermissionIdsRequest {
                role_codes: vec!["role-11".into()],
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "tenant scope required to query role ids by codes"
        );
        let state = Script::new()
            .q([permission(11, 100)])
            .q([role(11, 3, None)])
            .q([permission(11, 101)])
            .state();
        let request = with_headers(
            Request::new(ListPermissionIdsRequest {
                role_ids: vec![11],
                role_codes: vec!["role-11".into()],
                ..Default::default()
            }),
            &[("x-tenant-id", "3")],
        );
        let resp = svc_of(&state)
            .list_permission_ids(request)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.permission_ids, [100, 101]);
        // A failing query surfaces as Internal.
        let err = svc_of(&state_bare())
            .list_permission_ids(Request::new(by(Some(PermsBy::RoleId(11)))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── the user-role faces ───────────────────────────────────────────

    #[tokio::test]
    async fn list_user_role_ids_validates_the_target_user() {
        let req = |q: Option<UserRolesBy>| Request::new(ListUserRoleIDsRequest { query_by: q });
        // A non-id discriminator degrades to user 0 — which does not exist.
        let err = svc_of(&Script::new().none().state())
            .list_user_role_i_ds(req(None))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "target user not found")
        );
        let err = svc_of(&Script::new().none().state())
            .list_user_role_i_ds(req(Some(UserRolesBy::Username("alice".into()))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "target user not found");
        // A tenant operator cannot enumerate another tenant's user.
        let request = with_headers(
            Request::new(ListUserRoleIDsRequest {
                query_by: Some(UserRolesBy::UserId(7)),
            }),
            &[("x-tenant-id", "3")],
        );
        let err = svc_of(&Script::new().q([user(7, 2)]).state())
            .list_user_role_i_ds(request)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
        // Expired bindings ride through.
        let state = Script::new()
            .q([user(7, 3)])
            .q([binding(1, 7, 11), binding(2, 7, 12)])
            .state();
        let resp = svc_of(&state)
            .list_user_role_i_ds(req(Some(UserRolesBy::UserId(7))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.role_ids, [11, 12]);
        assert!(!sql_log(&state.db)[1]
            .split("WHERE")
            .nth(1)
            .unwrap_or("")
            .contains("\"end_at\""));
        // A failing binding query surfaces as Internal.
        let state = Script::new().q([user(7, 3)]).state();
        let err = svc_of(&state)
            .list_user_role_i_ds(req(Some(UserRolesBy::UserId(7))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_user_roles_lists_the_bindings_with_the_expiry_switch() {
        let req = |user_id: i64, include_expired: bool| {
            with_headers(
                Request::new(GetUserRolesRequest {
                    user_id,
                    include_expired,
                    ..Default::default()
                }),
                &[("x-tenant-id", "3")],
            )
        };
        let err = svc_of(&state_bare())
            .get_user_roles(req(0, false))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid parameter")
        );
        let err = svc_of(&Script::new().none().state())
            .get_user_roles(req(7, false))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "target user not found");
        // Without the switch only live bindings answer.
        let state = Script::new()
            .q([user(7, 3)])
            .q([binding(1, 7, 11), binding(2, 7, 12)])
            .state();
        let resp = svc_of(&state)
            .get_user_roles(req(7, false))
            .await
            .unwrap()
            .into_inner();
        let ids: Vec<_> = resp.bindings.iter().map(|b| b.role_id).collect();
        assert_eq!(ids, [Some(11), Some(12)]);
        // ACTIVE reads as its proto ordinal.
        assert_eq!(resp.bindings[0].status, Some(2));
        assert_eq!(resp.bindings[0].user_id, Some(7));
        assert!(
            sql_log(&state.db)[1].contains("\"end_at\" IS NULL"),
            "the live window rides the predicate"
        );
        let state = Script::new().q([user(7, 3)]).q([binding(1, 7, 11)]).state();
        svc_of(&state).get_user_roles(req(7, true)).await.unwrap();
        assert!(!sql_log(&state.db)[1]
            .split("WHERE")
            .nth(1)
            .unwrap_or("")
            .contains("\"end_at\""));
        // A failing binding query surfaces as Internal.
        let state = Script::new().q([user(7, 3)]).state();
        let err = svc_of(&state)
            .get_user_roles(req(7, false))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn assign_roles_checks_the_identity_the_target_and_each_role() {
        let req = |user_id: i64, role_ids: Vec<i64>| {
            with_headers(
                Request::new(AssignRolesToUserRequest {
                    user_id,
                    role_ids,
                    ..Default::default()
                }),
                &[("x-user-id", "42"), ("x-tenant-id", "3")],
            )
        };
        // The operator identity is mandatory; the payload must be complete.
        let err = svc_of(&state_bare())
            .assign_roles_to_user(Request::new(AssignRolesToUserRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unauthenticated, "user identity required")
        );
        let svc = svc_of(&state_bare());
        let err = svc
            .assign_roles_to_user(req(0, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid parameter"),
        );
        let err = svc.assign_roles_to_user(req(7, vec![])).await.unwrap_err();
        assert_eq!(err.message(), "invalid parameter");
        // The target user must exist and sit in the caller's tenant.
        let err = svc_of(&Script::new().none().state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "target user not found");
        let err = svc_of(&Script::new().q([user(7, 2)]).state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "cannot access a user in another tenant"
            )
        );
        // CanAssignRole: a missing or cross-tenant role reads as not found.
        let user_ = || Script::new().q([user(7, 3)]);
        let err = svc_of(&user_().none().state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "role"));
        let err = svc_of(&user_().q([role(11, 2, None)]).state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "role");
        // A disabled role is refused; the metadata row is mandatory.
        let disabled = sys_roles::Model {
            status: "OFF".into(),
            ..role(11, 3, None)
        };
        let err = svc_of(&user_().q([disabled]).state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::PermissionDenied, "role is not enabled")
        );
        let err = svc_of(&user_().q([role(11, 3, None)]).none().state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "role metadata")
        );
        // Templates, blocked-sync roles and the platform-admin template
        // are refused in turn.
        let role_ = || user_().q([role(11, 3, None)]);
        let err = svc_of(
            &role_()
                .q([metadata(
                    11,
                    Some(true),
                    Some("AUTO"),
                    Some("tenant:manager"),
                )])
                .state(),
        )
        .assign_roles_to_user(req(7, vec![11]))
        .await
        .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "role template cannot be assigned"
            )
        );
        let err = svc_of(
            &role_()
                .q([metadata(
                    11,
                    Some(false),
                    Some("BLOCKED"),
                    Some("tenant:manager"),
                )])
                .state(),
        )
        .assign_roles_to_user(req(7, vec![11]))
        .await
        .unwrap_err();
        assert_eq!(err.message(), "blocked-sync role cannot be assigned");
        let err = svc_of(
            &role_()
                .q([metadata(
                    11,
                    Some(false),
                    Some("AUTO"),
                    Some("platform:admin"),
                )])
                .state(),
        )
        .assign_roles_to_user(req(7, vec![11]))
        .await
        .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "platform admin template role cannot be assigned"
            )
        );
        // A failing role or metadata lookup surfaces as Internal.
        let err = svc_of(&user_().q_err(db_err()).state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let err = svc_of(&role_().q_err(db_err()).state())
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // The happy path: clear then bind, in one transaction. A role
        // without metadata flags passes on the defaults.
        let state = Script::new()
            .q([user(7, 3)])
            .q([role(11, 3, None)])
            .q([metadata(11, Some(false), Some("AUTO"), Some("tenant:user"))])
            .q([role(12, 3, None)])
            .q([metadata(12, None, None, None)])
            .exec(1)
            .q([binding(1, 7, 11)])
            .q([binding(2, 7, 12)])
            .state();
        svc_of(&state)
            .assign_roles_to_user(req(7, vec![11, 12]))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 10);
        assert_eq!(log[5], "BEGIN");
        assert!(
            log[6].starts_with("DELETE FROM \"sys_user_roles\""),
            "{}",
            log[6]
        );
        assert!(
            log[7].starts_with("INSERT INTO \"sys_user_roles\""),
            "{}",
            log[7]
        );
        assert!(
            log[8].starts_with("INSERT INTO \"sys_user_roles\""),
            "{}",
            log[8]
        );
        assert_eq!(log[9], "COMMIT");
        // A failing write surfaces as Internal.
        let state = Script::new()
            .q([user(7, 3)])
            .q([role(11, 3, None)])
            .q([metadata(11, None, None, None)])
            .state();
        let err = svc_of(&state)
            .assign_roles_to_user(req(7, vec![11]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn unassign_roles_scopes_the_delete_to_the_tenant() {
        let req = |user_id: i64, role_ids: Vec<i64>, tenant: &'static str| {
            with_headers(
                Request::new(UnassignRolesFromUserRequest {
                    user_id,
                    role_ids,
                    ..Default::default()
                }),
                &[("x-tenant-id", tenant)],
            )
        };
        let svc = svc_of(&state_bare());
        let err = svc
            .unassign_roles_from_user(req(0, vec![11], "0"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "invalid parameter"),
        );
        let err = svc
            .unassign_roles_from_user(req(7, vec![], "0"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");
        // A tenant operator's delete carries the tenant predicate.
        let state = Script::new().exec(2).state();
        let resp = svc_of(&state)
            .unassign_roles_from_user(req(7, vec![11, 12], "3"))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.removed_role_ids, [11, 12]);
        assert!(resp.not_found_role_ids.is_empty());
        let log = sql_log(&state.db);
        assert!(
            log[0].starts_with("DELETE FROM \"sys_user_roles\""),
            "{}",
            log[0]
        );
        assert!(log[0].contains("\"tenant_id\" = "), "{}", log[0]);
        assert!(log[0].contains("\"role_id\" IN ("), "{}", log[0]);
        // Platform callers delete across tenants.
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .unassign_roles_from_user(req(7, vec![11], "0"))
            .await
            .unwrap();
        assert!(!sql_log(&state.db)[0].contains("\"tenant_id\" = "));
        let err = svc
            .unassign_roles_from_user(req(7, vec![11], "0"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── the private helpers ───────────────────────────────────────────

    #[tokio::test]
    async fn parent_binding_and_cycle_check_in_isolation() {
        let bare = state_bare();
        // A root parent passes without a lookup.
        RoleService::validate_parent_binding(&bare.db, 11, 0, 3, &[1])
            .await
            .unwrap();
        RoleService::ensure_no_role_cycle(&bare.db, 11, 0)
            .await
            .unwrap();
        assert!(sql_log(&bare.db).is_empty());
        // The cycle check walks the chain and stops at a break.
        let state = Script::new()
            .q([role(12, 3, Some(13))])
            .q([role(13, 3, None)])
            .state();
        RoleService::ensure_no_role_cycle(&state.db, 11, 12)
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        let state = Script::new().q([role(12, 3, Some(13))]).state();
        RoleService::ensure_no_role_cycle(&state.db, 11, 12)
            .await
            .unwrap();
        // A parent in another tenant is refused before the cap check.
        let state = Script::new().q([role(12, 9, None)]).state();
        let err = RoleService::validate_parent_binding(&state.db, 11, 12, 3, &[1])
            .await
            .unwrap_err();
        assert_eq!(err.message(), "parent role must belong to the same tenant");
        assert_eq!(sql_log(&state.db).len(), 1);
    }

    #[tokio::test]
    async fn name_lookups_are_empty_on_empty_input_and_best_effort() {
        let bare = state_bare();
        // Tenant 0 and no parent: no lookup at all.
        assert!(tenant_names_of(&bare.db, &[role(11, 0, None)])
            .await
            .is_empty());
        assert!(parent_names_of(&bare.db, &[role(11, 0, None)])
            .await
            .is_empty());
        // A failing lookup answers empty.
        assert!(tenant_names_of(&bare.db, &[role(11, 3, None)])
            .await
            .is_empty());
        assert!(parent_names_of(&bare.db, &[role(11, 0, Some(10))])
            .await
            .is_empty());
        // Nameless rows contribute nothing.
        let state = Script::new()
            .q([sys_roles::Model {
                name: None,
                ..role(10, 3, None)
            }])
            .state();
        assert!(parent_names_of(&state.db, &[role(11, 3, Some(10))])
            .await
            .is_empty());
        let state = Script::new()
            .q([role(10, 3, None)])
            .q([sys_tenants::Model {
                name: None,
                ..tenant(3)
            }])
            .state();
        let parents = parent_names_of(&state.db, &[role(11, 3, Some(10))]).await;
        assert_eq!(parents.get(&10).map(String::as_str), Some("角色10"));
        assert!(tenant_names_of(&state.db, &[role(11, 3, None)])
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn target_user_validation_reads_the_scope() {
        let state = Script::new()
            .q([user(7, 2)])
            .q([user(7, 2)])
            .q([user(7, 2)])
            .state();
        assert_eq!(
            validate_target_user_tenant(&state.db, 0, 7)
                .await
                .unwrap()
                .id,
            7
        );
        assert_eq!(
            validate_target_user_tenant(&state.db, 2, 7)
                .await
                .unwrap()
                .id,
            7
        );
        let err = validate_target_user_tenant(&state.db, 3, 7)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::PermissionDenied,
                "cannot access a user in another tenant"
            )
        );
        let err = validate_target_user_tenant(&Script::new().none().state().db, 0, 7)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "target user not found")
        );
        let err = validate_target_user_tenant(&state_bare().db, 0, 7)
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn can_assign_role_reads_every_gate() {
        // A platform caller may reach any tenant's role; a role without
        // metadata flags passes on the defaults.
        let state = Script::new()
            .q([role(11, 2, None)])
            .q([metadata(11, None, None, None)])
            .state();
        can_assign_role(&state.db, 0, 11).await.unwrap();
        assert!(
            sql_log(&state.db)[1].contains("\"sys_role_metadata\""),
            "the metadata gate reads its own table"
        );
        // A failing metadata lookup surfaces as Internal.
        let state = Script::new().q([role(11, 0, None)]).q_err(db_err()).state();
        let err = can_assign_role(&state.db, 0, 11).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let err = can_assign_role(&state_bare().db, 0, 11).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
